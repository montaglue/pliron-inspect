//! The loops and dataflow views of a function: its loop nest, each loop
//! with what its own blocks (those in no inner loop) do.
//!
//! - **Loops**: what they read and write (as places with their indices),
//!   call, and compute (ops by kind).
//! - **Dataflow**: equations. A loop's recurrences (each loop-carried value
//!   before the loop, and what an iteration makes of it), then its stores and
//!   calls in order, each with the condition it happens under. Every value is
//!   written out to the loop variables, stack slots and arguments it comes
//!   from, integer arithmetic as an expanded polynomial, and a value chosen by
//!   branches as `if c { a } else { b }`: a normal form, which reads the same
//!   however a pass spelled the computation.

use std::collections::{BTreeMap, HashMap};

use super::{Decompiler, LoopHead};
use crate::render::Ir;
use crate::render::program::expr::Expr;
use crate::render::program::sem::{self, Sem, base_name};
use crate::render::program::views::{Writer, head_text};
use crate::render::program::{Cfg, Function};

use super::short_block_label;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Loops,
    Dataflow,
}

/// Write the `kind` view of function `f`.
pub fn write(w: &mut Writer, ir: &Ir, f: &Function, kind: Kind) {
    let cfg = Cfg::of(ir, f.body);
    let mut d = Decompiler::new(ir, cfg);
    d.expand = true;
    d.prepare();
    let signature = d.signature(f);
    let mut s = Summarizer {
        d,
        kind,
        atoms: Vec::new(),
        atom_index: HashMap::new(),
        named: HashMap::new(),
        loop_lines: Vec::new(),
    };
    s.loop_lines = vec![None; s.d.cfg.loops.len()];
    if kind == Kind::Dataflow && !s.d.machine {
        s.gate_merges();
    }
    let open = w.line(0, &format!("{signature} {{"), &[f.op]);
    if !s.d.cfg.is_empty() {
        if kind == Kind::Loops {
            s.slots(w);
        }
        s.level(w, None, 1);
    }
    w.line(0, "}", &[]);
    w.close(open);
    w.attribute_rest(&s.d.cfg, &s.loop_lines, open);
}

/// A condition, as an OR of ANDs of literals (an atom, or its negation).
#[derive(Clone, Debug, PartialEq)]
struct Dnf(Vec<Vec<(usize, bool)>>);

/// More terms than this are not simplified further.
const MAX_TERMS: usize = 48;

impl Dnf {
    fn always() -> Dnf {
        Dnf(vec![Vec::new()])
    }

    fn never() -> Dnf {
        Dnf(Vec::new())
    }

    fn is_always(&self) -> bool {
        self.0.iter().any(Vec::is_empty)
    }

    fn and(&self, literal: Option<(usize, bool)>) -> Dnf {
        let Some((atom, positive)) = literal else {
            return self.clone();
        };
        let mut out = Vec::new();
        for term in &self.0 {
            if term.contains(&(atom, !positive)) {
                continue;
            }
            let mut t = term.clone();
            if !t.contains(&(atom, positive)) {
                t.push((atom, positive));
                t.sort_unstable();
            }
            out.push(t);
        }
        Dnf(out)
    }

    fn or(&mut self, other: &Dnf) {
        self.0.extend(other.0.iter().cloned());
        self.simplify();
    }

    /// Drop duplicates and terms implied by smaller ones; merge terms that
    /// differ only in one literal's sign.
    fn simplify(&mut self) {
        if self.0.len() > MAX_TERMS {
            return;
        }
        loop {
            self.0.sort();
            self.0.dedup();
            let n = self.0.len();
            let mut changed = false;
            // Absorption: `a || a && b` is `a`.
            let mut keep = vec![true; n];
            for i in 0..n {
                for j in 0..n {
                    if i != j
                        && keep[i]
                        && keep[j]
                        && self.0[j].len() > self.0[i].len()
                        && self.0[i].iter().all(|l| self.0[j].contains(l))
                    {
                        keep[j] = false;
                        changed = true;
                    }
                }
            }
            let mut terms: Vec<Vec<(usize, bool)>> = self
                .0
                .drain(..)
                .zip(keep)
                .filter_map(|(t, k)| k.then_some(t))
                .collect();
            // Resolution: `a && x || a && !x` is `a`.
            'outer: for i in 0..terms.len() {
                for j in i + 1..terms.len() {
                    let (a, b) = (&terms[i], &terms[j]);
                    if a.len() != b.len() {
                        continue;
                    }
                    let differ: Vec<usize> = (0..a.len()).filter(|&k| a[k] != b[k]).collect();
                    if let [k] = differ[..]
                        && a[k].0 == b[k].0
                    {
                        let mut merged = a.clone();
                        merged.remove(k);
                        terms.remove(j);
                        terms[i] = merged;
                        changed = true;
                        break 'outer;
                    }
                }
            }
            self.0 = terms;
            if !changed {
                return;
            }
        }
    }

    fn literals(&self) -> usize {
        self.0.iter().map(Vec::len).sum()
    }

    fn to_expr(&self, atoms: &[Expr]) -> Expr {
        let literal = |&(atom, positive): &(usize, bool)| {
            let e = atoms[atom].clone();
            if positive { e } else { e.negate() }
        };
        let term = |t: &Vec<(usize, bool)>| {
            t.iter()
                .map(literal)
                .reduce(|a, b| Expr::And(Box::new(a), Box::new(b)))
                .unwrap_or(Expr::Lit("true".into()))
        };
        self.0
            .iter()
            .map(term)
            .reduce(|a, b| Expr::Or(Box::new(a), Box::new(b)))
            .unwrap_or(Expr::Lit("false".into()))
    }
}

struct Summarizer<'a> {
    d: Decompiler<'a>,
    kind: Kind,
    /// Branch conditions, by their printed form.
    atoms: Vec<Expr>,
    atom_index: HashMap<String, usize>,
    /// Merges used more than once, written as equations at their block:
    /// (name, value, ops).
    named: HashMap<usize, Vec<(String, Expr, Vec<u32>)>>,
    /// The line of each loop's head.
    loop_lines: Vec<Option<usize>>,
}

/// What an arithmetic op is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    /// The values the program computes.
    Compute,
    /// Addresses: indices and offsets of loads and stores.
    Address,
    /// Loop counters and the tests of branches.
    Control,
}

/// One level of a loop nest as a graph: its own blocks, each inner loop as
/// its header, and edges with the condition they are taken on.
struct Level {
    order: Vec<usize>,
    succ: HashMap<usize, Edges>,
}

/// A literal of a condition: an atom, and whether it holds or not.
type Literal = Option<(usize, bool)>;

/// The edges out of a node: where to, and on what condition.
type Edges = Vec<(usize, Literal)>;

impl<'a> Summarizer<'a> {
    fn atom(&mut self, e: Expr) -> usize {
        let key = e.print();
        if let Some(&i) = self.atom_index.get(&key) {
            return i;
        }
        self.atoms.push(e);
        self.atom_index.insert(key, self.atoms.len() - 1);
        self.atoms.len() - 1
    }

    /// The node `block` is at level `l`: itself, or the header of the inner
    /// loop holding it; `None` outside the level.
    fn node(&self, l: Option<usize>, block: usize) -> Option<usize> {
        let cfg = &self.d.cfg;
        if cfg.innermost[block] == l {
            return Some(block);
        }
        let mut at = cfg.innermost[block];
        while let Some(inner) = at {
            if cfg.loops[inner].parent == l {
                return Some(cfg.loops[inner].header);
            }
            at = cfg.loops[inner].parent;
        }
        None
    }

    /// Level `l` from `start`, in reverse postorder.
    fn level_graph(&mut self, l: Option<usize>, start: usize) -> Level {
        let cfg_len = self.d.cfg.len();
        let mut succ: HashMap<usize, Edges> = HashMap::new();
        let header = l.map(|l| self.d.cfg.loops[l].header);
        let mut seen = vec![false; cfg_len];
        let mut post = Vec::new();
        let mut stack = vec![(start, false)];
        while let Some((b, done)) = stack.pop() {
            if done {
                post.push(b);
                continue;
            }
            if seen[b] {
                continue;
            }
            seen[b] = true;
            stack.push((b, true));
            let edges = self.edges(l, b, header);
            for &(s, _) in edges.iter().rev() {
                if !seen[s] {
                    stack.push((s, false));
                }
            }
            succ.insert(b, edges);
        }
        post.reverse();
        Level { order: post, succ }
    }

    /// The edges out of node `b` of level `l`.
    fn edges(
        &mut self,
        l: Option<usize>,
        b: usize,
        header: Option<usize>,
    ) -> Vec<(usize, Option<(usize, bool)>)> {
        let cfg_inner = self.d.cfg.innermost[b];
        let mut out = Vec::new();
        if cfg_inner != l {
            // An inner loop: on to where it exits.
            let Some(inner) = self.d.cfg.loop_headed_by(b) else {
                return out;
            };
            for exit in self.d.cfg.exits(inner) {
                if let Some(n) = self.node(l, exit)
                    && Some(n) != header
                {
                    out.push((n, None));
                }
            }
            return out;
        }
        let succs = self.d.cfg.succ[b].clone();
        let cond = if succs.len() == 2 {
            self.d.terminator(b).and_then(|term| {
                let mut ops = Vec::new();
                let e = if self.d.machine {
                    self.d.machine_cond(b, term)
                } else {
                    let c = *self.d.op(term).operands.first()?;
                    self.d.expr(c, &mut ops)
                };
                Some(self.atom(e.simplify(true)))
            })
        } else {
            None
        };
        // The successors in the terminator's order: the first is taken when
        // the condition holds.
        let term_succs: Vec<usize> = self
            .d
            .terminator(b)
            .map(|t| {
                self.d
                    .op(t)
                    .successors
                    .iter()
                    .filter_map(|&x| self.d.index_of(x))
                    .collect()
            })
            .unwrap_or_default();
        // The header's test, and a branch out of the loop, are the loop's
        // control, not conditions on what the level does (a branch back to
        // the header, a `continue`, is).
        let leaves = term_succs.iter().any(|&s| self.node(l, s).is_none());
        let control = Some(b) == header || leaves;
        let stays: Vec<Option<usize>> = term_succs
            .iter()
            .map(|&s| self.node(l, s).filter(|&n| Some(n) != header))
            .collect();
        for (k, n) in stays.into_iter().enumerate() {
            let Some(n) = n else {
                continue;
            };
            let literal = match (cond, term_succs.len()) {
                (Some(c), 2) if term_succs[0] != term_succs[1] && !control => Some((c, k == 0)),
                _ => None,
            };
            out.push((n, literal));
        }
        out
    }

    /// The condition on which each node of `level` is reached from its start.
    fn reach(level: &Level) -> HashMap<usize, Dnf> {
        let mut reach: HashMap<usize, Dnf> = HashMap::new();
        if let Some(&start) = level.order.first() {
            reach.insert(start, Dnf::always());
        }
        for &b in &level.order {
            let Some(here) = reach.get(&b).cloned() else {
                continue;
            };
            for &(s, literal) in level.succ.get(&b).map(Vec::as_slice).unwrap_or(&[]) {
                let via = here.and(literal);
                reach.entry(s).or_insert_with(Dnf::never).or(&via);
            }
        }
        reach
    }

    /// Values merging branches, as the value each branch chooses.
    fn gate_merges(&mut self) {
        let n = self.d.cfg.len();
        let rpo = {
            let mut order: Vec<usize> = (0..n).filter(|&b| self.d.cfg.idom[b].is_some()).collect();
            // Dominators first: by depth in the dominator tree, then region order.
            let depth = |mut b: usize| {
                let mut k = 0;
                while let Some(p) = self.d.cfg.idom[b].filter(|&p| p != b) {
                    b = p;
                    k += 1;
                }
                k
            };
            order.sort_by_key(|&b| (depth(b), b));
            order
        };
        for m in rpo {
            let args = self.d.block_args(m).to_vec();
            if args.is_empty()
                || self.d.cfg.pred[m].len() < 2
                || self.d.cfg.loop_headed_by(m).is_some()
            {
                continue;
            }
            let Some(dom) = self.d.cfg.idom[m] else {
                continue;
            };
            let l = self.d.cfg.innermost[m];
            if self.d.cfg.innermost[dom] != l {
                continue;
            }
            let level = self.level_graph(l, dom);
            let reach = Self::reach(&level);
            // The condition of each edge into the merge.
            let mut ways: Vec<(Dnf, usize)> = Vec::new();
            for &p in &self.d.cfg.pred[m].clone() {
                let Some(node) = self.node(l, p) else {
                    continue;
                };
                let Some(r) = reach.get(&node) else {
                    continue;
                };
                let literal = level
                    .succ
                    .get(&node)
                    .and_then(|e| e.iter().find(|(s, _)| *s == m).map(|(_, lit)| *lit))
                    .flatten();
                ways.push((r.and(literal), p));
            }
            if ways.len() != self.d.cfg.pred[m].len() || ways.iter().any(|(c, _)| c.literals() > 8)
            {
                continue;
            }
            // Simpler conditions first, and of those the ones without `!`.
            ways.sort_by_key(|(c, _)| {
                let negated =
                    c.0.iter()
                        .flatten()
                        .filter(|(_, positive)| !positive)
                        .count();
                (c.literals(), negated)
            });
            for (k, &arg) in args.iter().enumerate() {
                let mut ops = Vec::new();
                let values: Vec<Expr> = ways
                    .iter()
                    .map(|(_, p)| {
                        let v = self.d.edge_args(*p, m).get(k).copied();
                        v.map_or(Expr::Undef, |v| self.d.expr(v, &mut ops).simplify(true))
                    })
                    .collect();
                let first = values[0].print();
                let gate = if values.iter().all(|v| v.print() == first) {
                    values[0].clone()
                } else {
                    // `if c1 { v1 } else if c2 { v2 } ... else { vn }`.
                    let mut e = values.last().expect("two or more").clone();
                    for i in (0..values.len() - 1).rev() {
                        let cond = ways[i].0.to_expr(&self.atoms);
                        e = Expr::Select(Box::new(cond), Box::new(values[i].clone()), Box::new(e));
                    }
                    e
                };
                let uses = self.d.users.get(&arg).map_or(0, Vec::len);
                if uses > 1 {
                    let name = self
                        .d
                        .names
                        .get(&arg)
                        .cloned()
                        .unwrap_or_else(|| format!("v{arg}"));
                    self.named.entry(m).or_default().push((name, gate, ops));
                } else {
                    self.d.gates.insert(arg, gate);
                }
            }
        }
    }

    /// What arithmetic op `op` is for, by what uses its value: only
    /// addresses (address), only branches and loop counters (control).
    fn role(&self, op: u32) -> Role {
        let mut seen = std::collections::HashSet::new();
        self.role_of(op, &mut seen)
    }

    fn role_of(&self, op: u32, seen: &mut std::collections::HashSet<u32>) -> Role {
        if !seen.insert(op) {
            return Role::Compute;
        }
        let Some(&v) = self.d.op(op).results.first() else {
            return Role::Compute;
        };
        let mut users = Vec::new();
        self.d.final_users(v, &mut users);
        if users.is_empty() {
            return Role::Compute;
        }
        let mut roles = users.iter().map(|&u| {
            let info = self.d.op(u);
            match self.d.sem_of(u) {
                Sem::Gep { .. } | Sem::PtrOffset => Role::Address,
                Sem::Load => Role::Address,
                Sem::Store { ptr, .. }
                    if info
                        .operands
                        .get(ptr)
                        .is_some_and(|&p| self.d.strip_casts(p) == v) =>
                {
                    Role::Address
                }
                Sem::CondBr
                    if info
                        .operands
                        .first()
                        .is_some_and(|&c| self.d.strip_casts(c) == v) =>
                {
                    Role::Control
                }
                Sem::Br | Sem::CondBr => {
                    // Passed to a loop header as its counter.
                    let counter = self.d.shapes.iter().enumerate().any(|(l, shape)| {
                        shape.iv.is_some() && self.d.absorbed_ops(l).contains(&op)
                    });
                    if counter {
                        Role::Control
                    } else {
                        Role::Compute
                    }
                }
                Sem::Binary(_) | Sem::Cmp(_) | Sem::Select => self.role_of(u, seen),
                _ => Role::Compute,
            }
        });
        let first = roles.next().unwrap_or(Role::Compute);
        if roles.all(|r| r == first) {
            first
        } else {
            Role::Compute
        }
    }

    // ---- Writing ----

    /// The function's stack slots (arrays and spilled aggregates).
    fn slots(&mut self, w: &mut Writer) {
        let mut slots: Vec<(String, String, u32)> = Vec::new();
        for b in 0..self.d.cfg.len() {
            for &op in self.d.block_ops(b) {
                if let Sem::Alloca { elem } = self.d.sem_of(op)
                    && let Some(&v) = self.d.op(op).results.first()
                    && !self.d.vars.contains(&v)
                {
                    let name = self.d.names.get(&v).cloned().unwrap_or_default();
                    let ty = elem.as_deref().map(sem::short_type).unwrap_or_default();
                    slots.push((name, ty, op));
                }
            }
        }
        if slots.is_empty() {
            return;
        }
        let text: Vec<String> = slots.iter().map(|(n, t, _)| format!("{n}: {t}")).collect();
        let ops: Vec<u32> = slots.iter().map(|(_, _, op)| *op).collect();
        w.line(1, &format!("stack  {}", text.join(", ")), &ops);
    }

    /// Write level `l` (the function's top when `None`).
    fn level(&mut self, w: &mut Writer, l: Option<usize>, indent: usize) {
        let start = l.map_or(0, |l| self.d.cfg.loops[l].header);
        match self.kind {
            Kind::Loops => {
                let own: Vec<usize> = match l {
                    None => (0..self.d.cfg.len())
                        .filter(|&b| self.d.cfg.innermost[b].is_none())
                        .collect(),
                    Some(l) => self.d.cfg.loops[l]
                        .blocks()
                        .filter(|&b| self.d.cfg.innermost[b] == Some(l))
                        .collect(),
                };
                self.summary(w, &own, indent);
                let level = self.level_graph(l, start);
                for &b in &level.order {
                    if let Some(c) = self.d.cfg.loop_headed_by(b)
                        && Some(c) != l
                        && self.d.cfg.loops[c].parent == l
                    {
                        self.write_loop(w, c, indent);
                    }
                }
            }
            Kind::Dataflow => {
                let level = self.level_graph(l, start);
                let reach = Self::reach(&level);
                for &b in &level.order {
                    if let Some(c) = self.d.cfg.loop_headed_by(b)
                        && Some(c) != l
                        && self.d.cfg.loops[c].parent == l
                    {
                        self.write_loop(w, c, indent);
                    } else if self.d.cfg.innermost[b] == l {
                        let guard = reach.get(&b).cloned().unwrap_or_else(Dnf::always);
                        self.effects(w, b, &guard, indent);
                    }
                }
            }
        }
    }

    fn write_loop(&mut self, w: &mut Writer, l: usize, indent: usize) {
        let h = self.d.cfg.loops[l].header;
        let mut ops = Vec::new();
        let (head, _) = self.d.loop_head(l, &mut ops);
        let iv = self.d.shapes[l].iv.map(|(pos, _)| pos);
        let args = self.d.block_args(h).to_vec();
        if self.kind == Kind::Dataflow {
            // The loop-carried values coming in.
            let entries: Vec<usize> = self.d.cfg.pred[h]
                .iter()
                .copied()
                .filter(|&p| !self.d.cfg.loops[l].contains(p))
                .collect();
            if let Some(&entry) = entries.first() {
                let values = self.d.edge_args(entry, h);
                for (k, &arg) in args.iter().enumerate() {
                    if Some(k) == iv {
                        continue;
                    }
                    let Some(&v) = values.get(k) else {
                        continue;
                    };
                    let mut line_ops = Vec::new();
                    let e = self.d.expr(v, &mut line_ops).simplify(true);
                    let name = self.d.names.get(&arg).cloned().unwrap_or_default();
                    w.line(indent, &format!("{name} ← {}", e.print()), &line_ops);
                }
            }
        }
        let label = short_block_label(&self.d.ir.block_label(self.d.cfg.blocks[h]));
        let head = match (&head, self.kind) {
            (LoopHead::For { .. }, _) => head_text(&head),
            (_, _) => head_text(&head),
        };
        let open = w.line(indent, &format!("{head} {{  // {label}"), &ops);
        self.loop_lines[l] = Some(open);
        if self.kind == Kind::Dataflow {
            // What an iteration makes of them.
            for (k, &arg) in args.iter().enumerate() {
                if Some(k) == iv {
                    continue;
                }
                let name = self.d.names.get(&arg).cloned().unwrap_or_default();
                let mut line_ops = Vec::new();
                let mut values: Vec<String> = Vec::new();
                for &latch in &self.d.cfg.loops[l].latches.clone() {
                    if let Some(&v) = self.d.edge_args(latch, h).get(k) {
                        let e = self.d.expr(v, &mut line_ops).simplify(true).print();
                        if !values.contains(&e) {
                            values.push(e);
                        }
                    }
                }
                if !values.is_empty() && values != [name.clone()] {
                    w.line(
                        indent + 1,
                        &format!("{name} ← {}", values.join("  |  ")),
                        &line_ops,
                    );
                }
            }
        }
        self.level(w, Some(l), indent + 1);
        w.line(indent, "}", &[]);
        w.close(open);
    }

    /// The equations of block `b`: its stores, calls and named merges.
    fn effects(&mut self, w: &mut Writer, b: usize, guard: &Dnf, indent: usize) {
        let suffix = if guard.is_always() {
            String::new()
        } else {
            format!("   if {}", guard.to_expr(&self.atoms).print())
        };
        if let Some(named) = self.named.remove(&b) {
            for (name, e, ops) in named {
                w.line(
                    indent,
                    &format!("{name} = {}", e.simplify(true).print()),
                    &ops,
                );
            }
        }
        let ops = self.d.block_ops(b).to_vec();
        let body = &ops[..ops.len().saturating_sub(1)];
        if self.d.machine {
            for &op in body {
                let info = self.d.op(op);
                let name = base_name(&info.opid);
                if (name.starts_with("st") || name == "call")
                    && let Some(text) = self.d.machine_text(info)
                {
                    w.line(
                        indent,
                        &format!("{}{suffix}", text.replace(" = ", " ← ")),
                        &[op],
                    );
                }
            }
            return;
        }
        for &op in body {
            let info = self.d.op(op);
            match self.d.sem_of(op) {
                Sem::Store { value, ptr } if info.operands.len() == 2 => {
                    let (v, p) = (info.operands[value], info.operands[ptr]);
                    let ty = self.d.ty(v);
                    let mut line_ops = vec![op];
                    let place = self.d.place_expr(p, ty, &mut line_ops).simplify(true);
                    let e = self.d.expr(v, &mut line_ops).simplify(true);
                    w.line(
                        indent,
                        &format!("{} ← {}{suffix}", place.print(), e.print()),
                        &line_ops,
                    );
                }
                Sem::Call { callee } => {
                    let used = info
                        .results
                        .first()
                        .is_some_and(|r| self.d.users.contains_key(r));
                    let single = info
                        .results
                        .first()
                        .is_some_and(|r| self.d.users.get(r).is_some_and(|u| u.len() == 1));
                    if single {
                        // Written where its value is used.
                        continue;
                    }
                    let mut line_ops = vec![op];
                    let args: Vec<Expr> = info
                        .operands
                        .clone()
                        .into_iter()
                        .map(|a| self.d.expr(a, &mut line_ops).simplify(true))
                        .collect();
                    let call = Expr::Call(
                        callee.map_or_else(|| "call".into(), |c| sem::short_name(&c)),
                        args,
                    )
                    .print();
                    let text = match (used, info.results.first()) {
                        (true, Some(&r)) => format!("{} = {call}{suffix}", self.d.name_of(r)),
                        _ => format!("{call}{suffix}"),
                    };
                    w.line(indent, &text, &line_ops);
                }
                Sem::Other if info.results.is_empty() && info.regions.is_empty() => {
                    let mut line_ops = vec![op];
                    let e = self.d.generic(op, &mut line_ops);
                    w.line(indent, &format!("{}{suffix}", e.print()), &line_ops);
                }
                _ => {}
            }
        }
        // What a function returns.
        if let Some(term) = self.d.terminator(b)
            && self.d.sem_of(term) == Sem::Return
            && !self.d.op(term).operands.is_empty()
        {
            let mut line_ops = vec![term];
            let values: Vec<String> = self
                .d
                .op(term)
                .operands
                .clone()
                .into_iter()
                .map(|v| self.d.expr(v, &mut line_ops).simplify(true).print())
                .collect();
            w.line(
                indent,
                &format!("return {}{suffix}", values.join(", ")),
                &line_ops,
            );
        }
    }

    /// What blocks `blocks` read, write, call and compute.
    fn summary(&mut self, w: &mut Writer, blocks: &[usize], indent: usize) {
        let mut reads: Vec<(String, Vec<u32>)> = Vec::new();
        let mut writes: Vec<(String, Vec<u32>)> = Vec::new();
        let mut calls: Vec<(String, Vec<u32>)> = Vec::new();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut address: BTreeMap<String, usize> = BTreeMap::new();
        let mut control: BTreeMap<String, usize> = BTreeMap::new();
        let mut compute_ops: Vec<u32> = Vec::new();
        let mut address_ops: Vec<u32> = Vec::new();
        let mut control_ops: Vec<u32> = Vec::new();
        let add = |list: &mut Vec<(String, Vec<u32>)>, text: String, op: u32| match list
            .iter_mut()
            .find(|(t, _)| *t == text)
        {
            Some((_, ops)) => ops.push(op),
            None => list.push((text, vec![op])),
        };
        for &b in blocks {
            for &op in self.d.block_ops(b) {
                let info = self.d.op(op);
                if self.d.machine {
                    let name = base_name(&info.opid);
                    if let Some(text) = self.d.machine_memory(info) {
                        if let Some((rd, place)) = text.split_once(" = ")
                            && name.starts_with("ld")
                        {
                            let _ = rd;
                            add(&mut reads, place.to_string(), op);
                        } else if let Some((place, _)) = text.split_once(" = ") {
                            add(&mut writes, place.to_string(), op);
                        } else {
                            add(&mut writes, "stack".into(), op);
                        }
                    } else if name == "call" {
                        let callee = sem::attr(info, "callee")
                            .map(|c| sem::short_name(&sem::symbol_text(c)));
                        add(&mut calls, callee.unwrap_or_else(|| "?".into()), op);
                    } else if !info.successors.is_empty() || matches!(name, "ret" | "brk") {
                    } else {
                        let kind = match name {
                            "mov" | "mov_imm" | "movz" | "movk" => "mov",
                            other => other,
                        };
                        *counts.entry(kind.to_string()).or_default() += 1;
                        compute_ops.push(op);
                    }
                    continue;
                }
                match self.d.sem_of(op) {
                    Sem::Load => {
                        let ty = info.results.first().map_or("", |&r| self.d.ty(r));
                        let Some(&p) = info.operands.first() else {
                            continue;
                        };
                        if self.d.vars.contains(&self.d.strip_casts(p)) {
                            continue;
                        }
                        let mut ops = Vec::new();
                        let place = self.d.place_expr(p, ty, &mut ops).simplify(false).print();
                        add(&mut reads, place, op);
                    }
                    Sem::Store { ptr, value } if info.operands.len() == 2 => {
                        if self
                            .d
                            .vars
                            .contains(&self.d.strip_casts(info.operands[ptr]))
                        {
                            continue;
                        }
                        let ty = self.d.ty(info.operands[value]);
                        let mut ops = Vec::new();
                        let place = self
                            .d
                            .place_expr(info.operands[ptr], ty, &mut ops)
                            .simplify(false)
                            .print();
                        add(&mut writes, place, op);
                    }
                    Sem::Call { callee } => {
                        add(
                            &mut calls,
                            callee.map_or_else(|| "?".into(), |c| sem::short_name(&c)),
                            op,
                        );
                    }
                    Sem::Binary(_) | Sem::Cmp(_) | Sem::Select => {
                        let name = base_name(&info.opid);
                        let kind = match self.d.sem_of(op) {
                            Sem::Cmp(_) => "cmp",
                            _ => name,
                        };
                        let role = self.role(op);
                        let counts = match role {
                            Role::Compute => &mut counts,
                            Role::Address => &mut address,
                            Role::Control => &mut control,
                        };
                        *counts.entry(kind.to_string()).or_default() += 1;
                        match role {
                            Role::Compute => compute_ops.push(op),
                            Role::Address => address_ops.push(op),
                            Role::Control => control_ops.push(op),
                        }
                    }
                    _ => {}
                }
            }
        }
        let list = |items: &[(String, Vec<u32>)]| {
            let mut text: Vec<String> = items.iter().take(6).map(|(t, _)| t.clone()).collect();
            if items.len() > 6 {
                text.push(format!("… {} more", items.len() - 6));
            }
            text.join(", ")
        };
        let all_ops = |items: &[(String, Vec<u32>)]| -> Vec<u32> {
            items.iter().flat_map(|(_, o)| o.iter().copied()).collect()
        };
        if !reads.is_empty() {
            w.line(
                indent,
                &format!("reads   {}", list(&reads)),
                &all_ops(&reads),
            );
        }
        if !writes.is_empty() {
            w.line(
                indent,
                &format!("writes  {}", list(&writes)),
                &all_ops(&writes),
            );
        }
        if !calls.is_empty() {
            w.line(
                indent,
                &format!("calls   {}", list(&calls)),
                &all_ops(&calls),
            );
        }
        let counted = |counts: BTreeMap<String, usize>| {
            let mut by_count: Vec<(String, usize)> = counts.into_iter().collect();
            by_count.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            by_count
                .iter()
                .map(|(k, n)| format!("{n} {k}"))
                .collect::<Vec<_>>()
                .join(" · ")
        };
        if !counts.is_empty() {
            w.line(
                indent,
                &format!("compute {}", counted(counts)),
                &compute_ops,
            );
        }
        if !address.is_empty() {
            w.line(
                indent,
                &format!("address {}", counted(address)),
                &address_ops,
            );
        }
        if !control.is_empty() {
            w.line(
                indent,
                &format!("control {}", counted(control)),
                &control_ops,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions_simplify() {
        // (a && b) || (a && !b) || !a  → always
        let mut d = Dnf::never();
        d.or(&Dnf::always().and(Some((0, true))).and(Some((1, true))));
        d.or(&Dnf::always().and(Some((0, true))).and(Some((1, false))));
        assert_eq!(d, Dnf(vec![vec![(0, true)]]));
        d.or(&Dnf::always().and(Some((0, false))));
        assert!(d.is_always());
        // a && !a is never.
        assert_eq!(
            Dnf::always().and(Some((0, true))).and(Some((0, false))),
            Dnf::never()
        );
    }
}
