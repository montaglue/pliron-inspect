//! A function's IR rebuilt as code: its control flow as structured
//! statements (`for` and `while` loops, `if`/`else`, `break`, `continue`,
//! and `goto` where nothing else fits) and its values as folded
//! expressions. A value is written where it is used when that is its only
//! use in the same block (a load only if nothing between may write
//! memory); otherwise it gets a `let`. Block arguments are variables:
//! a loop's induction variable becomes the loop's `for`, others are
//! assigned where control jumps to their block. Stack slots only loaded
//! and stored are variables too.
//!
//! Machine code (ops without SSA values, registers in attributes) is
//! rebuilt the same way, one statement per instruction.

use std::collections::{HashMap, HashSet};

use pliron_lsp_protocol::{Model, OpInfo, ValueDef};

use super::expr::{Expr, parse_int};
use super::sem::{self, BinOp, CmpOp, GepIndex, Sem, attr, base_name};
use super::{Cfg, Function};
use crate::render::Ir;

pub mod summary;

#[derive(Clone, Debug)]
pub enum Stmt {
    Line {
        text: String,
        ops: Vec<u32>,
    },
    If {
        cond: Expr,
        ops: Vec<u32>,
        then: Vec<Stmt>,
        els: Vec<Stmt>,
    },
    Loop {
        head: LoopHead,
        ops: Vec<u32>,
        body: Vec<Stmt>,
        /// The loop, by its index in the function's [Cfg].
        index: usize,
    },
    /// Where a block starts, for the `goto`s to it.
    Label {
        block: usize,
    },
}

#[derive(Clone, Debug)]
pub enum LoopHead {
    For {
        var: String,
        from: Expr,
        to: Expr,
        step: i64,
        inclusive: bool,
    },
    While(Expr),
    Loop,
}

/// A function rebuilt.
pub struct FunctionCode {
    /// The function's name, demangled.
    pub name: String,
    /// `fn name(arg0: ptr, ...)`.
    pub signature: String,
    pub op: u32,
    pub body: Vec<Stmt>,
    pub cfg: Cfg,
    /// Each block's own statements and how it ends, by [Cfg] index.
    pub blocks: Vec<BlockCode>,
    /// Each loop's head, by [Cfg] loop index.
    pub heads: Vec<LoopHead>,
    /// The blocks `goto`s jump to.
    pub goto_targets: HashSet<usize>,
    /// Whether the function is machine code (no SSA values).
    pub machine: bool,
}

#[derive(Clone, Debug, Default)]
pub struct BlockCode {
    /// The block's statements, with the ops each stands for.
    pub lines: Vec<(String, Vec<u32>)>,
    /// How control leaves it: `if cond`, `return x`, ...
    pub exit: Option<String>,
}

/// Rebuild function `f` of `ir`.
pub fn decompile(ir: &Ir, f: &Function) -> FunctionCode {
    let cfg = Cfg::of(ir, f.body);
    let mut d = Decompiler::new(ir, cfg);
    d.prepare();
    let signature = d.signature(f);
    let mut body = Vec::new();
    if !d.cfg.blocks.is_empty() {
        d.region(
            0,
            Ctx {
                lp: None,
                stop: None,
            },
            &mut body,
        );
    }
    let body = merge_conditions(body);
    let body = cleanup(body);
    let body = compress_runs(body);
    // Each loop's head as written (loops never reached stay `loop`).
    let mut heads = vec![LoopHead::Loop; d.shapes.len()];
    fn collect(stmts: &[Stmt], heads: &mut [LoopHead]) {
        for s in stmts {
            match s {
                Stmt::Loop {
                    head, body, index, ..
                } => {
                    heads[*index] = head.clone();
                    collect(body, heads);
                }
                Stmt::If { then, els, .. } => {
                    collect(then, heads);
                    collect(els, heads);
                }
                _ => {}
            }
        }
    }
    collect(&body, &mut heads);
    FunctionCode {
        name: sem::demangle(&f.symbol),
        signature,
        op: f.op,
        body,
        blocks: d.block_code,
        heads,
        goto_targets: d.goto_targets,
        machine: d.machine,
        cfg: d.cfg,
    }
}

/// Where a region of code is being rebuilt: the innermost loop it is in,
/// and the block where it ends (the merge point of the `if` it is an arm
/// of).
#[derive(Clone, Copy)]
struct Ctx {
    lp: Option<usize>,
    stop: Option<usize>,
}

struct Shape {
    head: LoopHead,
    /// Where control goes after the loop.
    follow: Option<usize>,
    /// The induction variable a `for` updates itself: (header argument
    /// position, value).
    iv: Option<(usize, u32)>,
}

struct Decompiler<'a> {
    ir: &'a Ir,
    model: &'a Model,
    cfg: Cfg,
    /// The block (by [Cfg] index) and position of each op of the body.
    place: HashMap<u32, (usize, usize)>,
    /// The ops using each value.
    users: HashMap<u32, Vec<u32>>,
    names: HashMap<u32, String>,
    /// Values written where they are used.
    inline: HashSet<u32>,
    /// Pure values nothing uses.
    dead: HashSet<u32>,
    /// Stack slots that are variables.
    vars: HashSet<u32>,
    /// The type of each stack slot.
    slot_types: HashMap<u32, String>,
    /// Values only a `for` uses, as its own increment.
    absorbed: HashSet<u32>,
    counters: HashMap<&'static str, usize>,
    emitted: Vec<bool>,
    goto_targets: HashSet<usize>,
    shapes: Vec<Shape>,
    /// Ops of jumps that wrote nothing, for the next statement.
    loose: Vec<u32>,
    machine: bool,
    /// Write every value where it is used (the summaries), merges as the
    /// values they choose (`gates`).
    expand: bool,
    gates: HashMap<u32, Expr>,
    /// Virtual registers set once, to a constant (machine code), and the ops
    /// setting them: the constant is written where they are read.
    machine_consts: HashMap<String, i64>,
    const_ops: HashSet<u32>,
    /// Machine ops a branch or `cset` reads as its condition.
    consumed: HashSet<u32>,
    block_code: Vec<BlockCode>,
}

const LOOP_VARS: [&str; 8] = ["i", "j", "k", "l", "m", "p", "q", "r"];

impl<'a> Decompiler<'a> {
    fn new(ir: &'a Ir, cfg: Cfg) -> Self {
        let n = cfg.len();
        Decompiler {
            ir,
            model: ir.model(),
            cfg,
            place: HashMap::new(),
            users: HashMap::new(),
            names: HashMap::new(),
            inline: HashSet::new(),
            dead: HashSet::new(),
            vars: HashSet::new(),
            slot_types: HashMap::new(),
            absorbed: HashSet::new(),
            counters: HashMap::new(),
            emitted: vec![false; n],
            goto_targets: HashSet::new(),
            shapes: Vec::new(),
            loose: Vec::new(),
            machine: false,
            expand: false,
            gates: HashMap::new(),
            consumed: HashSet::new(),
            machine_consts: HashMap::new(),
            const_ops: HashSet::new(),
            block_code: vec![BlockCode::default(); n],
        }
    }

    fn op(&self, op: u32) -> &'a OpInfo {
        &self.model.ops[op as usize]
    }

    fn block_ops(&self, block: usize) -> &'a [u32] {
        &self.model.blocks[self.cfg.blocks[block] as usize].ops
    }

    fn block_args(&self, block: usize) -> &'a [u32] {
        &self.model.blocks[self.cfg.blocks[block] as usize].args
    }

    fn terminator(&self, block: usize) -> Option<u32> {
        self.block_ops(block).last().copied()
    }

    fn fresh(&mut self, prefix: &'static str) -> String {
        let n = self.counters.entry(prefix).or_default();
        let name = format!("{prefix}{n}");
        *n += 1;
        name
    }

    /// The op defining `value`, if an op does.
    fn def_op(&self, value: u32) -> Option<u32> {
        match self.model.values.get(value as usize)?.def {
            ValueDef::Result { op, .. } => Some(op),
            _ => None,
        }
    }

    fn sem_of(&self, op: u32) -> Sem {
        sem::sem(self.op(op))
    }

    fn ty(&self, value: u32) -> &'a str {
        self.model
            .values
            .get(value as usize)
            .map_or("", |v| v.ty.as_str())
    }

    /// `value` with conversions looked through.
    fn strip_casts(&self, mut value: u32) -> u32 {
        while let Some(op) = self.def_op(value) {
            if self.sem_of(op) == Sem::Cast && !self.op(op).operands.is_empty() {
                value = self.op(op).operands[0];
            } else {
                break;
            }
        }
        value
    }

    fn prepare(&mut self) {
        for block in 0..self.cfg.len() {
            for (pos, &op) in self.block_ops(block).iter().enumerate() {
                self.place.insert(op, (block, pos));
                for &v in &self.op(op).operands {
                    self.users.entry(v).or_default().push(op);
                }
            }
        }
        let ops: Vec<u32> = self.place.keys().copied().collect();
        self.machine = !ops.is_empty()
            && ops.iter().all(|&op| {
                let info = self.op(op);
                info.results.is_empty() && info.operands.is_empty()
            })
            && ops.iter().any(|&op| {
                let info = self.op(op);
                info.attrs
                    .iter()
                    .any(|a| a.key.ends_with("_rd") || a.key.ends_with("_rn"))
            });
        if !self.cfg.is_empty() {
            for (k, &arg) in self.block_args(0).iter().enumerate() {
                self.names.insert(arg, format!("arg{k}"));
            }
        }
        if self.machine {
            self.prepare_machine();
        } else {
            self.decide_vars();
            self.decide_inline();
        }
        self.shapes = (0..self.cfg.loops.len()).map(|l| self.shape(l)).collect();
        self.absorb_increments();
        // Loop variables by depth; the other block arguments by role.
        for l in 0..self.cfg.loops.len() {
            if let Some((_, iv)) = self.shapes[l].iv {
                let depth = self.cfg.loops[l].depth;
                let name = LOOP_VARS
                    .get(depth - 1)
                    .map_or_else(|| format!("i{depth}"), |v| v.to_string());
                self.names.insert(iv, name);
            }
        }
        for block in 1..self.cfg.len() {
            let header = self.cfg.loop_headed_by(block).is_some();
            for &arg in self.block_args(block) {
                if !self.names.contains_key(&arg) {
                    let name = self.fresh(if header { "s" } else { "x" });
                    self.names.insert(arg, name);
                }
            }
        }
    }

    /// Stack slots whose address is only loaded from and stored to (through
    /// conversions) are variables.
    fn decide_vars(&mut self) {
        let allocas: Vec<(u32, u32)> = (0..self.cfg.len())
            .flat_map(|b| self.block_ops(b).iter().copied())
            .filter(|&op| matches!(self.sem_of(op), Sem::Alloca { .. }))
            .filter_map(|op| self.op(op).results.first().map(|&v| (op, v)))
            .collect();
        for (op, v) in allocas {
            let elem = match self.sem_of(op) {
                Sem::Alloca { elem } => elem,
                _ => None,
            };
            if let Some(e) = &elem {
                self.slot_types.insert(v, e.clone());
            }
            // A one-element array is a scalar.
            let scalar = elem
                .as_deref()
                .is_none_or(|e| sem::array_elem(e).is_none_or(|(_, n)| n == 1));
            if scalar && self.only_loaded_and_stored(v) {
                self.vars.insert(v);
                let name = self.fresh("var");
                self.names.insert(v, name);
            } else {
                let name = self.fresh(if scalar { "slot" } else { "arr" });
                self.names.insert(v, name);
            }
        }
    }

    fn only_loaded_and_stored(&self, ptr: u32) -> bool {
        let Some(users) = self.users.get(&ptr) else {
            return true;
        };
        users.iter().all(|&user| match self.sem_of(user) {
            Sem::Cast => self
                .op(user)
                .results
                .first()
                .is_some_and(|&r| self.only_loaded_and_stored(r)),
            Sem::Load => self.op(user).operands.first() == Some(&ptr),
            Sem::Store { value, ptr: p } => {
                let operands = &self.op(user).operands;
                operands.get(p) == Some(&ptr) && operands.get(value) != Some(&ptr)
            }
            _ => false,
        })
    }

    /// The ops that finally use `value`, looking through conversions.
    fn final_users(&self, value: u32, out: &mut Vec<u32>) {
        for &user in self.users.get(&value).map(Vec::as_slice).unwrap_or(&[]) {
            if self.sem_of(user) == Sem::Cast
                && let Some(&r) = self.op(user).results.first()
            {
                self.final_users(r, out);
            } else {
                out.push(user);
            }
        }
    }

    fn decide_inline(&mut self) {
        let ops: Vec<u32> = self.place.keys().copied().collect();
        for op in ops {
            let info = self.op(op);
            let [v] = info.results[..] else {
                continue;
            };
            let s = self.sem_of(op);
            let mut users = Vec::new();
            self.final_users(v, &mut users);
            let (block, pos) = self.place[&op];
            let same_block = users
                .iter()
                .all(|u| self.place.get(u).is_some_and(|&(b, _)| b == block));
            match s {
                Sem::Const(_) | Sem::Undef | Sem::Cast | Sem::AddressOf { .. } => {
                    self.inline.insert(v);
                }
                Sem::Binary(_)
                | Sem::Cmp(_)
                | Sem::Select
                | Sem::ExtractValue { .. }
                | Sem::InsertValue { .. } => {
                    if users.is_empty() {
                        self.dead.insert(v);
                    } else if users.len() == 1 && same_block {
                        self.inline.insert(v);
                    }
                }
                Sem::Gep { .. } | Sem::PtrOffset => {
                    if users.is_empty() {
                        self.dead.insert(v);
                    } else if same_block {
                        self.inline.insert(v);
                    }
                }
                Sem::Load if users.len() == 1 && same_block => {
                    let use_pos = self.place[&users[0]].1;
                    let ops = self.block_ops(block);
                    let clobbered = ops[pos + 1..use_pos.max(pos + 1)]
                        .iter()
                        .any(|&between| self.may_write(between));
                    if !clobbered {
                        self.inline.insert(v);
                    }
                }
                _ => {}
            }
        }
    }

    /// Whether `op` may write memory (or do anything else a load must not be
    /// moved across).
    fn may_write(&self, op: u32) -> bool {
        match self.sem_of(op) {
            Sem::Store { .. } | Sem::Call { .. } => true,
            Sem::Other => self.op(op).regions.is_empty() && self.op(op).results.is_empty(),
            _ => false,
        }
    }

    // ---- Loop shapes ----

    /// The operands `from`'s terminator passes to block `to`.
    fn edge_args(&self, from: usize, to: usize) -> Vec<u32> {
        let Some(term) = self.terminator(from) else {
            return Vec::new();
        };
        let info = self.op(term);
        let target = self.cfg.blocks[to];
        match self.sem_of(term) {
            Sem::Br => info.operands.clone(),
            Sem::CondBr => {
                let (a, b) = sem::cond_br_segments(info);
                if info.successors.first() == Some(&target) {
                    info.operands.get(1..1 + a).unwrap_or(&[]).to_vec()
                } else {
                    info.operands.get(1 + a..1 + a + b).unwrap_or(&[]).to_vec()
                }
            }
            _ => Vec::new(),
        }
    }

    fn index_of(&self, block: u32) -> Option<usize> {
        self.cfg.blocks.iter().position(|&b| b == block)
    }

    fn shape(&self, l: usize) -> Shape {
        let lp = &self.cfg.loops[l];
        let h = lp.header;
        let exits = self.cfg.exits(l);
        let mut follow = match exits.len() {
            0 => None,
            1 => Some(exits[0]),
            _ => None,
        };
        let plain = Shape {
            head: LoopHead::Loop,
            follow,
            iv: None,
        };
        let Some(term) = self.terminator(h) else {
            return plain;
        };
        let info = self.op(term);
        let is_cond = match self.sem_of(term) {
            Sem::CondBr => true,
            _ => self.machine && info.successors.len() == 2,
        };
        if !is_cond {
            if follow.is_none() {
                follow = exits.first().copied();
            }
            return Shape {
                head: LoopHead::Loop,
                follow,
                iv: None,
            };
        }
        let (Some(t), Some(f)) = (
            info.successors.first().and_then(|&b| self.index_of(b)),
            info.successors.get(1).and_then(|&b| self.index_of(b)),
        ) else {
            return plain;
        };
        let (in_t, in_f) = (lp.contains(t), lp.contains(f));
        if in_t == in_f {
            return Shape {
                head: LoopHead::Loop,
                follow: follow.or_else(|| exits.first().copied()),
                iv: None,
            };
        }
        let exit = if in_t { f } else { t };
        follow = Some(exit);
        if !self.header_is_a_test(h) {
            return Shape {
                head: LoopHead::Loop,
                follow,
                iv: None,
            };
        }
        if !self.machine
            && let Some((head, iv)) = self.for_loop(l, term, in_t)
        {
            return Shape {
                head,
                follow,
                iv: Some(iv),
            };
        }
        // The condition is built when the loop is written.
        Shape {
            head: LoopHead::While(Expr::Lit(String::new())),
            follow,
            iv: None,
        }
    }

    /// Whether the header does nothing but compute its exit test.
    fn header_is_a_test(&self, h: usize) -> bool {
        let ops = self.block_ops(h);
        ops[..ops.len().saturating_sub(1)].iter().all(|&op| {
            if self.machine {
                matches!(base_name(&self.op(op).opid), "cmp" | "tst")
                    || self.const_ops.contains(&op)
            } else {
                self.op(op)
                    .results
                    .iter()
                    .all(|v| self.inline.contains(v) || self.dead.contains(v))
            }
        })
    }

    /// The `for` a loop is: a header argument compared against a bound the
    /// loop does not change, starting from one value and stepping by a
    /// constant on every back edge.
    fn for_loop(
        &self,
        l: usize,
        term: u32,
        continue_on_true: bool,
    ) -> Option<(LoopHead, (usize, u32))> {
        let lp = &self.cfg.loops[l];
        let h = lp.header;
        let cond = *self.op(term).operands.first()?;
        let cmp_op = self.def_op(self.strip_casts(cond))?;
        let Sem::Cmp(mut op) = self.sem_of(cmp_op) else {
            return None;
        };
        let operands = &self.op(cmp_op).operands;
        let (a, b) = (self.strip_casts(operands[0]), self.strip_casts(operands[1]));
        let args = self.block_args(h);
        let (pos, bound) = match args.iter().position(|&x| x == a) {
            Some(pos) => (pos, operands[1]),
            None => {
                let pos = args.iter().position(|&x| x == b)?;
                op = op.swap();
                (pos, operands[0])
            }
        };
        if !continue_on_true {
            op = op.negate();
        }
        let iv = args[pos];
        let inclusive = match op {
            CmpOp::Lt | CmpOp::Ne => false,
            CmpOp::Le => true,
            _ => return None,
        };
        // The bound is the same on every iteration: a constant, or a value
        // from outside the loop.
        let bound_def = self.def_op(self.strip_casts(bound));
        let bound_inside = bound_def
            .filter(|&d| !matches!(self.sem_of(d), Sem::Const(_)))
            .and_then(|d| self.place.get(&d))
            .is_some_and(|&(blk, _)| lp.contains(blk));
        if bound_inside {
            return None;
        }
        let entries: Vec<usize> = self.cfg.pred[h]
            .iter()
            .copied()
            .filter(|&p| !lp.contains(p))
            .collect();
        let [entry] = entries[..] else {
            return None;
        };
        let init = *self.edge_args(entry, h).get(pos)?;
        let mut step = None;
        for &latch in &lp.latches {
            let next = *self.edge_args(latch, h).get(pos)?;
            let add = self.def_op(self.strip_casts(next))?;
            if self.sem_of(add) != Sem::Binary(BinOp::Add) {
                return None;
            }
            let ops = &self.op(add).operands;
            let (x, c) = if self.strip_casts(ops[0]) == iv {
                (ops[0], ops[1])
            } else if self.strip_casts(ops[1]) == iv {
                (ops[1], ops[0])
            } else {
                return None;
            };
            let _ = x;
            let k = self.def_op(c).and_then(|d| match self.sem_of(d) {
                Sem::Const(text) => parse_int(&text),
                _ => None,
            })?;
            if k <= 0 || step.is_some_and(|s| s != k) {
                return None;
            }
            step = Some(k);
        }
        let step = step?;
        if op == CmpOp::Ne && step != 1 {
            return None;
        }
        let _ = init;
        Some((
            LoopHead::For {
                var: String::new(),
                from: Expr::Lit(String::new()),
                to: Expr::Lit(String::new()),
                step,
                inclusive,
            },
            (pos, iv),
        ))
    }

    /// A `for`'s increments that nothing else uses are part of the `for`.
    fn absorb_increments(&mut self) {
        for l in 0..self.cfg.loops.len() {
            let Some((pos, _)) = self.shapes[l].iv else {
                continue;
            };
            let h = self.cfg.loops[l].header;
            for &latch in &self.cfg.loops[l].latches.clone() {
                let Some(&next) = self.edge_args(latch, h).get(pos) else {
                    continue;
                };
                let mut users = Vec::new();
                self.final_users(next, &mut users);
                let only_jumps = users.iter().all(|&u| {
                    let info = self.op(u);
                    !info.successors.is_empty()
                        && info
                            .operands
                            .iter()
                            .filter(|&&o| self.strip_casts(o) == next)
                            .count()
                            == 1
                        && self
                            .place
                            .get(&u)
                            .is_some_and(|&(b, _)| self.cfg.loops[l].latches.contains(&b))
                });
                if only_jumps {
                    self.absorbed.insert(self.strip_casts(next));
                }
            }
        }
    }

    /// The ops of loop `l`'s absorbed increments.
    fn absorbed_ops(&self, l: usize) -> Vec<u32> {
        let Some((pos, _)) = self.shapes[l].iv else {
            return Vec::new();
        };
        let h = self.cfg.loops[l].header;
        self.cfg.loops[l]
            .latches
            .iter()
            .filter_map(|&latch| self.edge_args(latch, h).get(pos).copied())
            .map(|v| self.strip_casts(v))
            .filter(|v| self.absorbed.contains(v))
            .filter_map(|v| self.def_op(v))
            .collect()
    }

    // ---- Names and expressions ----

    fn name_of(&mut self, value: u32) -> String {
        if let Some(name) = self.names.get(&value) {
            return name.clone();
        }
        let name = self.fresh("t");
        self.names.insert(value, name.clone());
        name
    }

    /// What `value` is, with the ops folded into it added to `ops`.
    fn expr(&mut self, value: u32, ops: &mut Vec<u32>) -> Expr {
        if self.expand {
            if let Some(gate) = self.gates.get(&value) {
                return gate.clone();
            }
            if let Some(op) = self.def_op(value)
                && self.expandable(op, value)
            {
                ops.push(op);
                return self.op_expr(op, ops);
            }
        }
        if let Some(name) = self.names.get(&value) {
            return Expr::Name(name.clone());
        }
        match self.def_op(value) {
            Some(op) if self.inline.contains(&value) => {
                ops.push(op);
                self.op_expr(op, ops)
            }
            Some(_) => Expr::Name(self.name_of(value)),
            None => Expr::Name(format!("v{value}")),
        }
    }

    /// Whether the summaries write `value` (defined by `op`) where it is
    /// used: all but stack slots, and calls used more than once.
    fn expandable(&self, op: u32, value: u32) -> bool {
        match self.sem_of(op) {
            Sem::Alloca { .. } | Sem::Other => false,
            Sem::Call { .. } => self.users.get(&value).is_some_and(|u| u.len() == 1),
            _ => !self.vars.contains(&value),
        }
    }

    /// What op `op` computes.
    fn op_expr(&mut self, op: u32, ops: &mut Vec<u32>) -> Expr {
        let info = self.op(op);
        let operands = info.operands.clone();
        match self.sem_of(op) {
            Sem::Const(text) => match parse_int(&text) {
                Some(v) => Expr::Int(v),
                None => Expr::Lit(text),
            },
            Sem::Undef => Expr::Undef,
            Sem::Binary(b) if operands.len() == 2 => {
                let x = self.expr(operands[0], ops);
                let y = self.expr(operands[1], ops);
                Expr::bin(b, x, y)
            }
            Sem::Cmp(c) if operands.len() == 2 => {
                let x = self.expr(operands[0], ops);
                let y = self.expr(operands[1], ops);
                Expr::cmp(c, x, y)
            }
            Sem::Cast if !operands.is_empty() => self.expr(operands[0], ops),
            Sem::Select if operands.len() == 3 => {
                let c = self.expr(operands[0], ops);
                let a = self.expr(operands[1], ops);
                let b = self.expr(operands[2], ops);
                Expr::Select(Box::new(c), Box::new(a), Box::new(b))
            }
            Sem::Load if !operands.is_empty() => {
                let ty = info.results.first().map_or("", |&r| self.ty(r));
                self.place_expr(operands[0], ty, ops)
            }
            Sem::Gep { .. } | Sem::PtrOffset => match self.address(op, ops) {
                Some((base, offset)) => Expr::Ref(Box::new(match offset {
                    Some(off) => Expr::Offset(Box::new(base), Box::new(off)),
                    None => base,
                })),
                None => self.generic(op, ops),
            },
            Sem::ExtractValue { indices } if !operands.is_empty() => {
                let e = self.expr(operands[0], ops);
                extract(e, &indices)
            }
            Sem::InsertValue { .. } => self.aggregate(op, ops),
            Sem::AddressOf { symbol } => Expr::Ref(Box::new(Expr::Name(sem::short_name(&symbol)))),
            Sem::Call { callee } => {
                let args = operands.iter().map(|&a| self.expr(a, ops)).collect();
                Expr::Call(
                    callee.map_or_else(|| "call".into(), |c| sem::short_name(&c)),
                    args,
                )
            }
            _ => self.generic(op, ops),
        }
    }

    /// An op shown as itself: `dialect.op(operands)`.
    fn generic(&mut self, op: u32, ops: &mut Vec<u32>) -> Expr {
        let info = self.op(op);
        let args = info
            .operands
            .clone()
            .into_iter()
            .map(|a| self.expr(a, ops))
            .collect();
        Expr::Call(info.opid.clone(), args)
    }

    /// An aggregate built by a chain of `insert_value`s.
    fn aggregate(&mut self, op: u32, ops: &mut Vec<u32>) -> Expr {
        // Walk back the chain of inserts written in place.
        let mut chain = vec![op];
        let mut at = op;
        while let Some(&base) = self.op(at).operands.first() {
            match self.def_op(base) {
                Some(prev)
                    if self.inline.contains(&base)
                        && matches!(self.sem_of(prev), Sem::InsertValue { .. }) =>
                {
                    ops.push(prev);
                    chain.push(prev);
                    at = prev;
                }
                _ => break,
            }
        }
        let first = *chain.last().expect("non-empty");
        let base_value = self.op(first).operands.first().copied();
        let base = base_value.map(|b| self.expr(b, ops));
        let base = match base {
            Some(Expr::Undef) | None => None,
            Some(other) => Some(Box::new(other)),
        };
        let mut elems = Vec::new();
        for &insert in chain.iter().rev() {
            let Sem::InsertValue { indices } = self.sem_of(insert) else {
                continue;
            };
            let Some(&value) = self.op(insert).operands.get(1) else {
                continue;
            };
            let e = self.expr(value, ops);
            elems.push((indices, e));
        }
        Expr::Aggregate(base, elems)
    }

    /// The address op `op` (a gep or pointer offset) computes, as a base
    /// expression and a byte offset (`None`: zero), where its types allow.
    fn address(&mut self, op: u32, ops: &mut Vec<u32>) -> Option<(Expr, Option<Expr>)> {
        let info = self.op(op);
        let operands = info.operands.clone();
        let base_value = *operands.first()?;
        match self.sem_of(op) {
            Sem::Gep { elem, indices } => {
                let mut ty = elem;
                let mut terms: Vec<Expr> = Vec::new();
                for (k, index) in indices.iter().enumerate() {
                    let stride = if k == 0 {
                        sem::size_of(&ty)?
                    } else {
                        let (inner, _) = sem::array_elem(&ty)?;
                        ty = inner;
                        sem::size_of(&ty)?
                    };
                    let i = match index {
                        GepIndex::Const(c) => Expr::Int(*c),
                        GepIndex::Operand(o) => self.expr(*operands.get(*o)?, ops),
                    };
                    terms.push(Expr::bin(BinOp::Mul, i, Expr::Int(stride as i64)));
                }
                let base = self.expr(base_value, ops);
                let offset = terms
                    .into_iter()
                    .reduce(|a, b| Expr::bin(BinOp::Add, a, b))
                    .map(|e| e.simplify(false))
                    .filter(|e| e.as_int() != Some(0));
                Some((base, offset))
            }
            Sem::PtrOffset => {
                let count = self.expr(*operands.get(1)?, ops);
                let size = pointee_size(self.ty(base_value)).unwrap_or(1);
                let base = self.expr(base_value, ops);
                let offset = Expr::bin(BinOp::Mul, count, Expr::Int(size as i64)).simplify(false);
                Some((base, Some(offset).filter(|e| e.as_int() != Some(0))))
            }
            _ => None,
        }
    }

    /// The memory `ptr` points to, read or written as a `ty`: a variable,
    /// `base[index]`, or `*ptr`.
    fn place_expr(&mut self, ptr: u32, ty: &str, ops: &mut Vec<u32>) -> Expr {
        let root = self.strip_casts(ptr);
        if self.vars.contains(&root) {
            return Expr::Name(self.names[&root].clone());
        }
        if let Some(def) = self.def_op(root)
            && self.inline.contains(&root)
            && matches!(self.sem_of(def), Sem::Gep { .. } | Sem::PtrOffset)
        {
            let mut inner = Vec::new();
            if let Some((base, offset)) = self.address(def, &mut inner) {
                ops.push(def);
                ops.extend(inner);
                let size = sem::size_of(ty).unwrap_or(1);
                return match offset {
                    None => match &base {
                        Expr::Name(_) => Expr::Index(Box::new(base), Box::new(Expr::Int(0))),
                        _ => Expr::Deref(Box::new(base)),
                    },
                    Some(off) => match off.divided_by(size) {
                        Some(index) => Expr::Index(Box::new(base), Box::new(index)),
                        None => Expr::Deref(Box::new(Expr::Offset(Box::new(base), Box::new(off)))),
                    },
                };
            }
        }
        let p = self.expr(ptr, ops);
        if let Some(slot) = self.slot_types.get(&root) {
            // The whole slot (an aggregate, or as large as the slot), or its
            // first element.
            let aggregate = ty.starts_with("llvm.struct") || ty.starts_with("llvm.array");
            return if aggregate
                || (sem::size_of(slot).is_some() && sem::size_of(slot) == sem::size_of(ty))
            {
                p
            } else {
                Expr::Index(Box::new(p), Box::new(Expr::Int(0)))
            };
        }
        Expr::Deref(Box::new(p))
    }

    // ---- Statements ----

    fn signature(&mut self, f: &Function) -> String {
        let name = sem::demangle(&f.symbol);
        if self.cfg.is_empty() {
            return format!("fn {name}()");
        }
        let params: Vec<String> = self
            .block_args(0)
            .iter()
            .map(|&a| format!("{}: {}", self.names[&a], sem::short_type(self.ty(a))))
            .collect();
        let ret = attr(self.op(f.op), "func_type")
            .and_then(return_type)
            .map(|r| format!(" -> {r}"))
            .unwrap_or_default();
        format!("fn {name}({}){ret}", params.join(", "))
    }

    /// The statements of block `block` (all but its terminator).
    fn block_body(&mut self, block: usize, out: &mut Vec<Stmt>) {
        let ops = self.block_ops(block);
        let body = &ops[..ops.len().saturating_sub(1)];
        let mut lines = Vec::new();
        if self.machine {
            let mut k = 0;
            while k < body.len() {
                let (line, used) = self.machine_line(body, k);
                if let Some(line) = line {
                    lines.push(line);
                }
                k += used.max(1);
            }
        } else {
            for &op in body {
                if let Some(line) = self.statement(op) {
                    lines.push(line);
                }
            }
        }
        for (text, ops) in &lines {
            out.push(Stmt::Line {
                text: text.clone(),
                ops: ops.clone(),
            });
        }
        self.block_code[block].lines.extend(lines);
    }

    /// The statement op `op` is, if it is one.
    fn statement(&mut self, op: u32) -> Option<(String, Vec<u32>)> {
        let info = self.op(op);
        let mut ops = vec![op];
        let s = self.sem_of(op);
        let text = match s {
            Sem::Store { value, ptr } if info.operands.len() == 2 => {
                let (v, p) = (info.operands[value], info.operands[ptr]);
                let ty = self.ty(v);
                let place = self.place_expr(p, ty, &mut ops);
                let e = self.expr(v, &mut ops).simplify(false);
                assignment_text(&place.simplify(false).print(), &e.print())
            }
            Sem::Alloca { elem } => {
                let v = *info.results.first()?;
                if self.vars.contains(&v) {
                    return None;
                }
                let name = self.names[&v].clone();
                match elem {
                    Some(e) => format!("let mut {name}: {};", sem::short_type(&e)),
                    None => format!("let mut {name};"),
                }
            }
            Sem::Call { callee } => {
                let args: Vec<Expr> = info
                    .operands
                    .clone()
                    .into_iter()
                    .map(|a| self.expr(a, &mut ops).simplify(false))
                    .collect();
                let call = Expr::Call(
                    callee.map_or_else(|| "call".into(), |c| sem::short_name(&c)),
                    args,
                )
                .print();
                match info.results[..] {
                    [v] if self.users.contains_key(&v) => {
                        format!("let {} = {call};", self.name_of(v))
                    }
                    _ => format!("{call};"),
                }
            }
            _ => match info.results[..] {
                [] => {
                    let e = self.generic(op, &mut ops);
                    format!("{};", e.print())
                }
                [v] => {
                    if self.inline.contains(&v)
                        || self.dead.contains(&v)
                        || self.vars.contains(&v)
                        || self.absorbed.contains(&v)
                    {
                        return None;
                    }
                    let e = self.op_expr(op, &mut ops).simplify(false);
                    format!("let {} = {};", self.name_of(v), e.print())
                }
                ref many => {
                    let names: Vec<String> = many.iter().map(|&v| self.name_of(v)).collect();
                    let e = self.generic(op, &mut ops);
                    format!("let ({}) = {};", names.join(", "), e.print())
                }
            },
        };
        ops.sort_unstable();
        ops.dedup();
        Some((text, ops))
    }

    /// The assignments of a jump from `from` to `to`: `to`'s arguments get
    /// the values passed (but a `for`'s own variable). One line, a tuple
    /// assignment when several change.
    fn moves(&mut self, from: usize, to: usize, out: &mut Vec<Stmt>) {
        let args = self.edge_args(from, to);
        let params = self.block_args(to).to_vec();
        let skip = self
            .cfg
            .loop_headed_by(to)
            .and_then(|l| self.shapes[l].iv.map(|(pos, _)| pos));
        let entering = self
            .cfg
            .loop_headed_by(to)
            .is_some_and(|l| !self.cfg.loops[l].contains(from));
        let mut ops = Vec::new();
        let mut lhs = Vec::new();
        let mut rhs = Vec::new();
        for (k, (&param, &arg)) in params.iter().zip(&args).enumerate() {
            if Some(k) == skip {
                continue;
            }
            let name = self
                .names
                .get(&param)
                .cloned()
                .unwrap_or_else(|| format!("v{param}"));
            let e = self.expr(arg, &mut ops).simplify(false);
            if e.print() == name {
                continue;
            }
            lhs.push(name);
            rhs.push(e.print());
        }
        if lhs.is_empty() {
            return;
        }
        ops.sort_unstable();
        ops.dedup();
        // Only a jump back to a loop's header can pass values computed from
        // the very variables it sets: then the assignment is parallel.
        let back = self.cfg.loop_headed_by(to).is_some() && !entering;
        let parallel =
            back && lhs.len() > 1 && rhs.iter().any(|r| lhs.iter().any(|l| mentions(r, l)));
        let texts: Vec<String> = if parallel {
            vec![format!("({}) = ({});", lhs.join(", "), rhs.join(", "))]
        } else {
            lhs.iter()
                .zip(&rhs)
                .map(|(l, r)| {
                    if entering {
                        format!("let mut {l} = {r};")
                    } else {
                        assignment_text(l, r)
                    }
                })
                .collect()
        };
        for (k, text) in texts.into_iter().enumerate() {
            let line_ops = if k == 0 { ops.clone() } else { Vec::new() };
            self.block_code[from]
                .lines
                .push((text.clone(), line_ops.clone()));
            out.push(Stmt::Line {
                text,
                ops: line_ops,
            });
        }
    }

    /// A trivial block: nothing but assignments and a jump, so it may be
    /// written again where a second path reaches it.
    fn trivial(&self, block: usize) -> bool {
        let ops = self.block_ops(block);
        let Some((&term, body)) = ops.split_last() else {
            return false;
        };
        !self.machine
            && self.sem_of(term) == Sem::Br
            && self.cfg.loop_headed_by(block).is_none()
            && body.iter().all(|&op| {
                self.op(op)
                    .results
                    .iter()
                    .all(|v| self.inline.contains(v) || self.dead.contains(v))
                    && !matches!(self.sem_of(op), Sem::Store { .. } | Sem::Call { .. })
            })
    }

    /// Write the code from block `start` until it ends or reaches
    /// `ctx.stop`.
    fn region(&mut self, start: usize, ctx: Ctx, out: &mut Vec<Stmt>) {
        let mut cur = start;
        loop {
            if Some(cur) == ctx.stop {
                return;
            }
            if let Some(l) = self.cfg.loop_headed_by(cur)
                && Some(l) != ctx.lp
                && !self.emitted[cur]
            {
                match self.emit_loop(l, out) {
                    Some(next) => match self.jump(next, ctx, out) {
                        Some(next) => {
                            cur = next;
                            continue;
                        }
                        None => return,
                    },
                    None => return,
                }
            }
            if self.emitted[cur] && !self.trivial(cur) {
                self.goto_targets.insert(cur);
                let label = self.short_label(cur);
                self.push_line(out, format!("goto {label};"), Vec::new());
                return;
            }
            self.emitted[cur] = true;
            out.push(Stmt::Label { block: cur });
            self.block_body(cur, out);
            let Some(term) = self.terminator(cur) else {
                return;
            };
            let info = self.op(term);
            let successors: Vec<usize> = info
                .successors
                .iter()
                .filter_map(|&b| self.index_of(b))
                .collect();
            if self.machine {
                match self.machine_exit(cur, term, &successors, ctx, out) {
                    Some(next) => {
                        cur = next;
                        continue;
                    }
                    None => return,
                }
            }
            match self.sem_of(term) {
                Sem::Br if successors.len() == 1 => {
                    let to = successors[0];
                    self.moves(cur, to, out);
                    self.attach(out, term);
                    match self.jump(to, ctx, out) {
                        Some(next) => cur = next,
                        None => return,
                    }
                }
                Sem::CondBr if successors.len() == 2 => {
                    let mut ops = vec![term];
                    let cond = self.expr(info.operands[0], &mut ops).simplify(false);
                    self.block_code[cur].exit = Some(format!("if {}", cond.print()));
                    let (t, f) = (successors[0], successors[1]);
                    let merge = self.merge_point(cur, ctx);
                    let inner = Ctx {
                        lp: ctx.lp,
                        stop: merge.or(ctx.stop),
                    };
                    let then = self.arm(cur, t, inner);
                    let els = self.arm(cur, f, inner);
                    ops.sort_unstable();
                    ops.dedup();
                    out.push(Stmt::If {
                        cond,
                        ops,
                        then,
                        els,
                    });
                    match merge {
                        Some(m) if Some(m) != ctx.stop => cur = m,
                        _ => return,
                    }
                }
                Sem::Return => {
                    let mut ops = vec![term];
                    let values: Vec<String> = info
                        .operands
                        .clone()
                        .into_iter()
                        .map(|v| self.expr(v, &mut ops).simplify(false).print())
                        .collect();
                    let text = match values.len() {
                        0 => "return;".to_string(),
                        1 => format!("return {};", values[0]),
                        _ => format!("return ({});", values.join(", ")),
                    };
                    self.block_code[cur].exit = Some(text.trim_end_matches(';').to_string());
                    self.push_line(out, text, ops);
                    return;
                }
                Sem::Unreachable => {
                    self.block_code[cur].exit = Some("unreachable".into());
                    self.push_line(out, "unreachable!();".into(), vec![term]);
                    return;
                }
                _ => {
                    // A terminator of unknown meaning: shown, then its
                    // successors as gotos.
                    let mut ops = vec![term];
                    let e = self.generic(term, &mut ops);
                    self.push_line(out, format!("{};", e.print()), ops);
                    for s in successors {
                        self.goto_targets.insert(s);
                        let label = self.short_label(s);
                        self.push_line(out, format!("goto {label};"), Vec::new());
                    }
                    return;
                }
            }
        }
    }

    /// The code of one arm of an `if`: the jump's assignments, then the
    /// target's code until the merge point.
    fn arm(&mut self, from: usize, to: usize, ctx: Ctx) -> Vec<Stmt> {
        let mut body = Vec::new();
        self.moves(from, to, &mut body);
        if let Some(next) = self.jump(to, ctx, &mut body) {
            self.region(next, ctx, &mut body);
        }
        body
    }

    /// Where the arms of block `block`'s branch meet again, if inside the
    /// loop being written (else they leave it on their own).
    fn merge_point(&self, block: usize, ctx: Ctx) -> Option<usize> {
        let m = self.cfg.ipdom[block]?;
        if let Some(l) = ctx.lp {
            let lp = &self.cfg.loops[l];
            if !lp.contains(m) || m == lp.header {
                return None;
            }
        }
        Some(m)
    }

    /// A jump to `to` in context `ctx`: `continue`, `break`, a `goto`, or
    /// the block to go on with.
    fn jump(&mut self, to: usize, ctx: Ctx, out: &mut Vec<Stmt>) -> Option<usize> {
        if let Some(l) = ctx.lp {
            let lp = &self.cfg.loops[l];
            if to == lp.header {
                self.push_line(out, "continue;".into(), Vec::new());
                return None;
            }
            if !lp.contains(to) {
                if Some(to) == self.shapes[l].follow {
                    self.push_line(out, "break;".into(), Vec::new());
                    return None;
                }
                // Out of several loops at once.
                let mut outer = self.cfg.loops[l].parent;
                while let Some(o) = outer {
                    let label = self.loop_label(o);
                    if to == self.cfg.loops[o].header {
                        self.push_line(out, format!("continue {label};"), Vec::new());
                        return None;
                    }
                    if Some(to) == self.shapes[o].follow {
                        self.push_line(out, format!("break {label};"), Vec::new());
                        return None;
                    }
                    outer = self.cfg.loops[o].parent;
                }
                self.goto_targets.insert(to);
                let label = self.short_label(to);
                self.push_line(out, format!("goto {label};"), Vec::new());
                return None;
            }
        }
        if Some(to) == ctx.stop {
            return None;
        }
        Some(to)
    }

    /// Write loop `l`; returns where control goes after it.
    fn emit_loop(&mut self, l: usize, out: &mut Vec<Stmt>) -> Option<usize> {
        let h = self.cfg.loops[l].header;
        let follow = self.shapes[l].follow;
        let ctx = Ctx {
            lp: Some(l),
            stop: None,
        };
        let mut body = Vec::new();
        let mut ops = Vec::new();
        let head = match self.shapes[l].head.clone() {
            LoopHead::Loop => {
                self.region(h, ctx, &mut body);
                LoopHead::Loop
            }
            _ => {
                // The header only tests: the test is the loop's.
                self.emitted[h] = true;
                body.push(Stmt::Label { block: h });
                let (head, inside) = self.loop_head(l, &mut ops);
                let inside = inside.expect("a tested loop has a way in");
                self.block_code[h].exit = Some(match &head {
                    LoopHead::For { var, to, .. } => format!("if {var} < {}", to.print()),
                    LoopHead::While(c) => format!("if {}", c.print()),
                    LoopHead::Loop => String::new(),
                });
                self.moves(h, inside, &mut body);
                if let Some(next) = self.jump(inside, ctx, &mut body) {
                    self.region(next, ctx, &mut body);
                }
                head
            }
        };
        // What the absorbed increments computed is the loop's too.
        ops.extend(self.absorbed_ops(l));
        ops.sort_unstable();
        ops.dedup();
        let tested = !matches!(head, LoopHead::Loop);
        out.push(Stmt::Loop {
            head,
            ops,
            body,
            index: l,
        });
        // A loop that tests in its header leaves from there.
        if tested && let Some(f) = follow {
            self.moves(h, f, out);
        }
        follow
    }

    /// The head of loop `l` (its `for` or `while`, with the expressions in
    /// it) and, for a loop testing in its header, the block it goes on with
    /// while the test holds.
    fn loop_head(&mut self, l: usize, ops: &mut Vec<u32>) -> (LoopHead, Option<usize>) {
        let h = self.cfg.loops[l].header;
        let shape = self.shapes[l].head.clone();
        if matches!(shape, LoopHead::Loop) {
            return (LoopHead::Loop, None);
        }
        let Some(term) = self.terminator(h) else {
            return (LoopHead::Loop, None);
        };
        ops.push(term);
        ops.extend(self.block_ops(h).iter().copied());
        let info = self.op(term);
        let successors: Vec<usize> = info
            .successors
            .iter()
            .filter_map(|&b| self.index_of(b))
            .collect();
        let Some(inside) = successors
            .iter()
            .copied()
            .find(|&s| self.cfg.loops[l].contains(s))
        else {
            return (LoopHead::Loop, None);
        };
        let continue_on_true = successors.first() == Some(&inside);
        let head = if self.machine {
            let cond = self.machine_cond(h, term);
            LoopHead::While(if continue_on_true {
                cond
            } else {
                cond.negate()
            })
        } else {
            match shape {
                LoopHead::For {
                    step, inclusive, ..
                } => {
                    let (pos, iv) = self.shapes[l].iv.expect("a for has its variable");
                    let entry = self.cfg.pred[h]
                        .iter()
                        .copied()
                        .find(|&p| !self.cfg.loops[l].contains(p))
                        .expect("a for has its entry");
                    let init = self.edge_args(entry, h)[pos];
                    let from = self.expr(init, ops).simplify(false);
                    let cmp = self
                        .def_op(self.strip_casts(info.operands[0]))
                        .expect("a compare");
                    ops.push(cmp);
                    let cmp_operands = self.op(cmp).operands.clone();
                    let bound = if self.strip_casts(cmp_operands[0]) == iv {
                        cmp_operands[1]
                    } else {
                        cmp_operands[0]
                    };
                    let to = self.expr(bound, ops).simplify(false);
                    LoopHead::For {
                        var: self.names[&iv].clone(),
                        from,
                        to,
                        step,
                        inclusive,
                    }
                }
                _ => {
                    let cond = self.expr(info.operands[0], ops).simplify(false);
                    LoopHead::While(if continue_on_true {
                        cond
                    } else {
                        cond.negate()
                    })
                }
            }
        };
        (head, Some(inside))
    }

    fn push_line(&mut self, out: &mut Vec<Stmt>, text: String, mut ops: Vec<u32>) {
        ops.append(&mut self.loose);
        out.push(Stmt::Line { text, ops });
    }

    /// Give a jump op that wrote nothing to the statement before it.
    fn attach(&mut self, out: &mut [Stmt], op: u32) {
        match out.last_mut() {
            Some(Stmt::Line { ops, .. }) => ops.push(op),
            _ => self.loose.push(op),
        }
    }

    fn short_label(&self, block: usize) -> String {
        let label = self.ir.block_label(self.cfg.blocks[block]);
        short_block_label(&label)
    }

    fn loop_label(&self, l: usize) -> String {
        let label = self.short_label(self.cfg.loops[l].header);
        format!("'{}", label.trim_start_matches('^'))
    }

    // ---- Machine code ----

    /// Machine ops a later one reads as its condition: a `cmp` read by the
    /// block's branch or by a `cset`.
    fn prepare_machine(&mut self) {
        // Virtual registers set once to a constant (`mov_imm`, or `movz` and
        // the `movk`s right after it).
        let mut defs: HashMap<String, Vec<(usize, usize, u32)>> = HashMap::new();
        for block in 0..self.cfg.len() {
            for (pos, &op) in self.block_ops(block).iter().enumerate() {
                let info = self.op(op);
                let name = base_name(&info.opid);
                if name.starts_with("st") {
                    continue;
                }
                if let Some(rd) = attr(info, "rd")
                    && rd.starts_with("vr")
                {
                    defs.entry(rd.to_string())
                        .or_default()
                        .push((block, pos, op));
                }
            }
        }
        for (rd, ops) in defs {
            let (block, pos, first) = ops[0];
            let info = self.op(first);
            let mut value = match base_name(&info.opid) {
                "mov_imm" | "movz" => imm(info) << imm_of(info, "shift").unwrap_or(0),
                _ => continue,
            };
            let mut ok = true;
            for (k, &(b, p, op)) in ops.iter().enumerate().skip(1) {
                let ki = self.op(op);
                if base_name(&ki.opid) != "movk" || b != block || p != pos + k {
                    ok = false;
                    break;
                }
                let shift = imm_of(ki, "shift").unwrap_or(0);
                value = (value & !(0xffff << shift)) | (imm(ki) << shift);
            }
            if ok {
                self.machine_consts.insert(rd, value);
                self.const_ops.extend(ops.iter().map(|&(_, _, op)| op));
            }
        }
        for block in 0..self.cfg.len() {
            let ops = self.block_ops(block);
            let mut last_cmp = None;
            for &op in ops {
                match base_name(&self.op(op).opid) {
                    "cmp" | "tst" => last_cmp = Some(op),
                    "cset" | "b_cond" | "csel" => {
                        if let Some(c) = last_cmp.take() {
                            self.consumed.insert(c);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Register `key` of machine op `info`, or the constant it holds.
    fn mreg(&self, info: &OpInfo, key: &str) -> Expr {
        match attr(info, key).and_then(|r| self.machine_consts.get(r)) {
            Some(&v) => Expr::Int(v),
            None => reg(info, key),
        }
    }

    /// The second operand of machine op `info`, constants written out.
    fn moperand2(&self, info: &OpInfo) -> Expr {
        match attr(info, "rm") {
            Some(_) => self.mreg(info, "rm"),
            None => operand2(info),
        }
    }

    /// The condition of a machine branch `term` ending block `block`.
    fn machine_cond(&self, block: usize, term: u32) -> Expr {
        let info = self.op(term);
        match base_name(&info.opid) {
            "cbnz" => Expr::cmp(CmpOp::Ne, self.mreg(info, "rn"), Expr::Int(0)),
            "cbz" => Expr::cmp(CmpOp::Eq, self.mreg(info, "rn"), Expr::Int(0)),
            _ => {
                let cond = attr(info, "cond").unwrap_or("?");
                let ops = self.block_ops(block);
                let cmp = ops
                    .iter()
                    .rev()
                    .copied()
                    .find(|&op| matches!(base_name(&self.op(op).opid), "cmp" | "tst"));
                match (cmp, CmpOp::from_condition(cond)) {
                    (Some(c), Some(op)) => {
                        let ci = self.op(c);
                        Expr::cmp(op, self.mreg(ci, "rn"), self.moperand2(ci))
                    }
                    _ => Expr::Name(format!("flags.{cond}")),
                }
            }
        }
    }

    /// How a machine block ends; returns the block to go on with.
    fn machine_exit(
        &mut self,
        block: usize,
        term: u32,
        successors: &[usize],
        ctx: Ctx,
        out: &mut Vec<Stmt>,
    ) -> Option<usize> {
        let info = self.op(term);
        let name = base_name(&info.opid);
        match successors.len() {
            1 => {
                self.attach(out, term);
                self.jump(successors[0], ctx, out)
            }
            2 => {
                let mut ops = vec![term];
                ops.extend(
                    self.block_ops(block)
                        .iter()
                        .copied()
                        .filter(|op| self.consumed.contains(op)),
                );
                let cond = self.machine_cond(block, term);
                self.block_code[block].exit = Some(format!("if {}", cond.print()));
                let merge = self.merge_point(block, ctx);
                let inner = Ctx {
                    lp: ctx.lp,
                    stop: merge.or(ctx.stop),
                };
                let then = self.arm(block, successors[0], inner);
                let els = self.arm(block, successors[1], inner);
                ops.sort_unstable();
                ops.dedup();
                out.push(Stmt::If {
                    cond,
                    ops,
                    then,
                    els,
                });
                match merge {
                    Some(m) if Some(m) != ctx.stop => Some(m),
                    _ => None,
                }
            }
            _ => {
                let text = match name {
                    "ret" | "return" => "return;".to_string(),
                    "brk" | "udf" => "trap();".to_string(),
                    _ => format!(
                        "{};",
                        self.machine_text(info).unwrap_or_else(|| name.to_string())
                    ),
                };
                self.block_code[block].exit = Some(text.trim_end_matches(';').to_string());
                self.push_line(out, text, vec![term]);
                None
            }
        }
    }

    /// The statement the machine op at `body[k]` is (with the ops after it
    /// it merges with), and how many ops it took.
    fn machine_line(&self, body: &[u32], k: usize) -> (Option<(String, Vec<u32>)>, usize) {
        let op = body[k];
        if self.consumed.contains(&op) || self.const_ops.contains(&op) {
            return (None, 1);
        }
        let info = self.op(op);
        let name = base_name(&info.opid);
        // movz + movk...: one constant.
        if name == "movz"
            && let Some(rd) = attr(info, "rd")
        {
            let mut value = (imm(info) as u64) << imm_of(info, "shift").unwrap_or(0);
            let mut used = 1;
            let mut ops = vec![op];
            while let Some(&next) = body.get(k + used) {
                let ni = self.op(next);
                if base_name(&ni.opid) == "movk" && attr(ni, "rd") == Some(rd) {
                    let shift = imm_of(ni, "shift").unwrap_or(0);
                    value = (value & !(0xffffu64 << shift)) | ((imm(ni) as u64) << shift);
                    ops.push(next);
                    used += 1;
                } else {
                    break;
                }
            }
            let mut text = String::new();
            text.push_str(rd);
            text.push_str(" = ");
            text.push_str(&Expr::Int(value as i64).print());
            text.push(';');
            return (Some((text, ops)), used);
        }
        // adrp + add_lo12 of the same symbol: its address.
        if name == "adrp"
            && let (Some(rd), Some(&next)) = (attr(info, "rd"), body.get(k + 1))
            && base_name(&self.op(next).opid) == "add_lo12"
            && attr(self.op(next), "rd") == Some(rd)
        {
            let symbol = attr(info, "callee")
                .map(sem::symbol_text)
                .unwrap_or_default();
            return (
                Some((
                    format!("{rd} = &{};", sem::short_name(&symbol)),
                    vec![op, next],
                )),
                2,
            );
        }
        if name == "cset"
            && let Some(rd) = attr(info, "rd")
        {
            let cond = attr(info, "cond").unwrap_or("?");
            let cmp = body[..k]
                .iter()
                .rev()
                .copied()
                .find(|&o| matches!(base_name(&self.op(o).opid), "cmp" | "tst"));
            let e = match (cmp, CmpOp::from_condition(cond)) {
                (Some(c), Some(o)) => {
                    let ci = self.op(c);
                    Expr::cmp(o, self.mreg(ci, "rn"), self.moperand2(ci))
                }
                _ => Expr::Name(format!("flags.{cond}")),
            };
            let mut ops = vec![op];
            ops.extend(cmp);
            return (Some((format!("{rd} = {};", e.print()), ops)), 1);
        }
        (
            self.machine_text(info)
                .map(|text| (format!("{text};"), vec![op])),
            1,
        )
    }

    /// One machine op as a statement (without the `;`).
    fn machine_text(&self, info: &OpInfo) -> Option<String> {
        let name = base_name(&info.opid);
        let rd = attr(info, "rd");
        let binary = |sym: &str| -> Option<String> {
            Some(format!(
                "{} = {} {sym} {}",
                rd?,
                self.mreg(info, "rn").print(),
                self.moperand2(info).print()
            ))
        };
        Some(match name {
            "mov" => format!(
                "{} = {}",
                rd?,
                if attr(info, "rm").is_some() {
                    self.mreg(info, "rm").print()
                } else {
                    self.mreg(info, "rn").print()
                }
            ),
            "mov_imm" | "movz" => format!(
                "{} = {}",
                rd?,
                Expr::Int(imm(info) << imm_of(info, "shift").unwrap_or(0)).print()
            ),
            "movk" => format!(
                "{}[{}..+16] = {}",
                rd?,
                imm_of(info, "shift").unwrap_or(0),
                Expr::Int(imm(info)).print()
            ),
            "add" => binary("+")?,
            "sub" => binary("-")?,
            "mul" => binary("*")?,
            "udiv" | "sdiv" => binary("/")?,
            "and" => binary("&")?,
            "or" | "orr" => binary("|")?,
            "xor" | "eor" => binary("^")?,
            "shl" | "lsl" => binary("<<")?,
            "lsr" | "asr" => binary(">>")?,
            "umulh" | "smulh" => format!(
                "{} = mulhi({}, {})",
                rd?,
                self.mreg(info, "rn").print(),
                self.moperand2(info).print()
            ),
            "cmp" | "tst" => format!(
                "flags = {name}({}, {})",
                self.mreg(info, "rn").print(),
                self.moperand2(info).print()
            ),
            "add_sp_offset" => format!("{} = sp + {}", rd?, imm(info)),
            "sub_sp_imm" => format!("sp -= {}", imm(info)),
            "add_sp_imm" => format!("sp += {}", imm(info)),
            "call" => format!(
                "{}()",
                attr(info, "callee").map(|c| sem::short_name(&sem::symbol_text(c)))?
            ),
            "adr_literal" => format!(
                "{} = &{}",
                rd?,
                attr(info, "literal_label").map(sem::symbol_text)?
            ),
            "adr_function" | "adrp" | "adr" => format!(
                "{} = &{}",
                rd?,
                attr(info, "callee").map(|c| sem::short_name(&sem::symbol_text(c)))?
            ),
            "add_lo12" => format!(
                "{} = {} + lo12(&{})",
                rd?,
                self.mreg(info, "rn").print(),
                attr(info, "callee").map(|c| sem::short_name(&sem::symbol_text(c)))?
            ),
            _ => {
                return self
                    .machine_memory(info)
                    .or_else(|| Some(generic_machine(info)));
            }
        })
    }

    /// Loads, stores, pushes and pops.
    fn machine_memory(&self, info: &OpInfo) -> Option<String> {
        let name = base_name(&info.opid);
        let rd = attr(info, "rd")?;
        let (mnemonic, mode) = name.split_once('_')?;
        let (load, width) = match mnemonic {
            "ldr" => (true, 64),
            "ldrw" | "ldrsw" => (true, 32),
            "ldrh" | "ldrsh" => (true, 16),
            "ldrb" | "ldrsb" => (true, 8),
            "str" => (false, 64),
            "strw" => (false, 32),
            "strh" => (false, 16),
            "strb" => (false, 8),
            _ => return None,
        };
        let offset = imm(info);
        let address = match mode {
            "sp_offset" => format!("sp + {offset}"),
            "reg_offset" => {
                let base = attr(info, "rn")?;
                if offset == 0 {
                    base.to_string()
                } else {
                    format!("{base} + {offset}")
                }
            }
            "pre_sp" if !load => return Some(format!("push {rd}")),
            "post_sp" if load => return Some(format!("pop {rd}")),
            _ => return None,
        };
        let place = format!("mem{width}[{address}]");
        Some(if load {
            format!("{rd} = {place}")
        } else {
            format!("{place} = {}", self.mreg(info, "rd").print())
        })
    }
}

/// Element `indices` of aggregate `e`: read from the elements it was built
/// from where they are known.
fn extract(e: Expr, indices: &[u64]) -> Expr {
    if let Expr::Aggregate(None, elems) = &e {
        if let Some((_, found)) = elems
            .iter()
            .rev()
            .find(|(path, _)| path.as_slice() == indices)
        {
            return found.clone();
        }
        let inner: Vec<(Vec<u64>, Expr)> = elems
            .iter()
            .filter(|(path, _)| path.len() > indices.len() && path.starts_with(indices))
            .map(|(path, x)| (path[indices.len()..].to_vec(), x.clone()))
            .collect();
        if !inner.is_empty() {
            return Expr::Aggregate(None, inner);
        }
    }
    let mut e = e;
    for i in indices {
        e = Expr::Field(Box::new(e), i.to_string());
    }
    e
}

/// Whether `text` mentions the name `name` (as a whole word).
fn mentions(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + name.len()..].chars().next();
        let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        !word(before) && !word(after)
    })
}

/// `lhs = rhs;`, or `lhs += rest;` when the sum adds to `lhs` itself.
fn assignment_text(lhs: &str, rhs: &str) -> String {
    if let Some(rest) = rhs.strip_suffix(&format!(" + {lhs}"))
        && !rest.contains(" if ")
    {
        return format!("{lhs} += {rest};");
    }
    if let Some(rest) = rhs.strip_prefix(&format!("{lhs} + ")) {
        return format!("{lhs} += {rest};");
    }
    if let Some(rest) = rhs.strip_prefix(&format!("{lhs} - ")) {
        return format!("{lhs} -= {rest};");
    }
    format!("{lhs} = {rhs};")
}

fn reg(info: &OpInfo, key: &str) -> Expr {
    Expr::Name(attr(info, key).unwrap_or("?").to_string())
}

/// The second operand of a machine op: its `rm` register, else its
/// immediate.
fn operand2(info: &OpInfo) -> Expr {
    match attr(info, "rm") {
        Some(rm) => Expr::Name(rm.to_string()),
        None => Expr::Int(imm(info)),
    }
}

fn imm_of(info: &OpInfo, key: &str) -> Option<i64> {
    attr(info, key).and_then(|t| parse_int(&sem::constant_text(t)))
}

fn imm(info: &OpInfo) -> i64 {
    imm_of(info, "imm").unwrap_or(0)
}

fn generic_machine(info: &OpInfo) -> String {
    let fields: Vec<String> = info
        .attrs
        .iter()
        .filter(|a| {
            !a.key.ends_with("op_id")
                && !a.key.ends_with("derived_from")
                && !a.key.ends_with("given_names")
                && !a.key.ends_with("inlined_from")
        })
        .map(|a| {
            let key = a.key.rsplit_once('_').map_or(a.key.as_str(), |(_, k)| k);
            format!("{key}={}", a.text)
        })
        .collect();
    format!("{} {}", info.opid, fields.join(", "))
        .trim_end()
        .to_string()
}

/// The pointee size of a pointer type that names its pointee
/// (`mir.ptr <builtin.integer ui8, ...>`).
fn pointee_size(ty: &str) -> Option<u64> {
    let inner = ty.trim().strip_prefix("mir.ptr")?.trim();
    let inner = inner.strip_prefix('<')?;
    // The pointee runs to the first top-level comma.
    let mut depth = 0i32;
    for (i, c) in inner.char_indices() {
        match c {
            '<' | '[' | '(' => depth += 1,
            '>' | ']' | ')' => depth -= 1,
            ',' if depth == 0 => return sem::size_of(&inner[..i]),
            _ => {}
        }
    }
    None
}

/// A function type's result: `llvm.func <llvm.void (...)>` → none,
/// `builtin.function <(...) -> (i64)>` → `i64`.
fn return_type(func_type: &str) -> Option<String> {
    let t = func_type.trim();
    if let Some((_, results)) = t.rsplit_once("-> (") {
        let results = results.trim_end_matches('>').trim_end_matches(')').trim();
        return (!results.is_empty()).then(|| {
            results
                .split(", ")
                .map(sem::short_type)
                .collect::<Vec<_>>()
                .join(", ")
        });
    }
    let body = t.strip_prefix("llvm.func")?.trim().strip_prefix('<')?;
    // The result runs to the parameters' `(` outside brackets.
    let mut depth = 0i32;
    let mut end = body.len();
    for (i, c) in body.char_indices() {
        match c {
            '<' | '[' => depth += 1,
            '>' | ']' => depth -= 1,
            '(' if depth == 0 => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    let ret = body[..end].trim();
    (ret != "llvm.void" && !ret.is_empty()).then(|| sem::short_type(ret))
}

/// A block label as the rebuilt code names it: `^bb6_block9v1` → `^bb6`.
pub fn short_block_label(label: &str) -> String {
    match label.split_once('_') {
        Some((head, _)) if head.len() > 1 => head.to_string(),
        _ => label.to_string(),
    }
}

// ---- Cleanup ----

/// Whether control never goes past `stmts` (they end in a jump).
fn diverges(stmts: &[Stmt]) -> bool {
    match stmts.last() {
        Some(Stmt::Line { text, .. }) => {
            text.starts_with("break")
                || text.starts_with("continue")
                || text.starts_with("return")
                || text.starts_with("goto ")
                || text.starts_with("unreachable!")
                || text.starts_with("trap(")
        }
        Some(Stmt::If { then, els, .. }) => diverges(then) && diverges(els),
        _ => false,
    }
}

/// Statements without their ops, to compare them.
fn shape_text(stmts: &[Stmt]) -> String {
    let mut out = String::new();
    for s in stmts {
        match s {
            Stmt::Line { text, .. } => {
                out.push_str(text);
                out.push('\n');
            }
            Stmt::If {
                cond, then, els, ..
            } => {
                out.push_str(&format!(
                    "if {} {{\n{}}} else {{\n{}}}\n",
                    cond.print(),
                    shape_text(then),
                    shape_text(els)
                ));
            }
            Stmt::Loop { body, index, .. } => {
                out.push_str(&format!("loop{index} {{\n{}}}\n", shape_text(body)));
            }
            Stmt::Label { .. } => {}
        }
    }
    out
}

/// `&&` and `||` for nested branches that share an arm, innermost first
/// (before arms that assign become values, which would hide the sharing).
fn merge_conditions(stmts: Vec<Stmt>) -> Vec<Stmt> {
    stmts
        .into_iter()
        .map(|s| match s {
            Stmt::If {
                cond,
                ops,
                then,
                els,
            } => merge_if(cond, ops, merge_conditions(then), merge_conditions(els)),
            Stmt::Loop {
                head,
                ops,
                body,
                index,
            } => Stmt::Loop {
                head,
                ops,
                body: merge_conditions(body),
                index,
            },
            other => other,
        })
        .collect()
}

fn merge_if(cond: Expr, mut ops: Vec<u32>, then: Vec<Stmt>, els: Vec<Stmt>) -> Stmt {
    let then_code = shape_text(&then);
    let els_code = shape_text(&els);
    // `if a { if b { T } else { E } } else { E }` → `if a && b { T } else { E }`.
    if let [
        Stmt::If {
            cond: inner,
            ops: inner_ops,
            then: t2,
            els: e2,
        },
    ] = then_labels_dropped(&then).as_slice()
        && shape_text(e2) == els_code
    {
        ops.extend(inner_ops);
        let cond = Expr::And(Box::new(cond), Box::new(inner.clone()));
        return merge_if(cond, ops, t2.clone(), els);
    }
    // `if a { T } else { if b { T } else { E } }` → `if a || b { T } else { E }`.
    if let [
        Stmt::If {
            cond: inner,
            ops: inner_ops,
            then: t2,
            els: e2,
        },
    ] = then_labels_dropped(&els).as_slice()
        && shape_text(t2) == then_code
    {
        ops.extend(inner_ops);
        let cond = Expr::Or(Box::new(cond), Box::new(inner.clone()));
        return merge_if(cond, ops, then, e2.clone());
    }
    Stmt::If {
        cond,
        ops,
        then,
        els,
    }
}

/// Make rebuilt statements read like code: no `continue` where a loop
/// body ends anyway, no `else` after an arm that jumps away, `&&` and `||`
/// for branches that share an arm, and `x = if c { a } else { b }` for
/// arms that only assign.
fn cleanup(stmts: Vec<Stmt>) -> Vec<Stmt> {
    let mut out: Vec<Stmt> = Vec::new();
    for s in stmts {
        match s {
            Stmt::Loop {
                head,
                ops,
                body,
                index,
            } => {
                let mut body = body;
                strip_trailing_continue(&mut body);
                let body = cleanup(body);
                out.push(Stmt::Loop {
                    head,
                    ops,
                    body,
                    index,
                });
            }
            Stmt::If {
                cond,
                ops,
                then,
                els,
            } => {
                let then = cleanup(then);
                let els = cleanup(els);
                for s in simplify_if(cond, ops, then, els) {
                    out.push(s);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn strip_trailing_continue(body: &mut Vec<Stmt>) {
    // Labels do not count as statements here.
    let last = body.iter().rposition(|s| !matches!(s, Stmt::Label { .. }));
    let Some(last) = last else {
        return;
    };
    match &mut body[last] {
        Stmt::Line { text, ops } if text == "continue;" => {
            let ops = std::mem::take(ops);
            body.remove(last);
            give_ops(body, ops);
        }
        Stmt::If { then, els, .. } => {
            strip_trailing_continue(then);
            strip_trailing_continue(els);
        }
        _ => {}
    }
}

/// Give `ops` to the last statement that can take them.
fn give_ops(body: &mut [Stmt], extra: Vec<u32>) {
    if extra.is_empty() {
        return;
    }
    for s in body.iter_mut().rev() {
        match s {
            Stmt::Line { ops, .. } | Stmt::If { ops, .. } | Stmt::Loop { ops, .. } => {
                ops.extend(extra);
                return;
            }
            Stmt::Label { .. } => {}
        }
    }
}

fn simplify_if(cond: Expr, mut ops: Vec<u32>, then: Vec<Stmt>, els: Vec<Stmt>) -> Vec<Stmt> {
    let then_code = shape_text(&then);
    let els_code = shape_text(&els);
    // Both arms the same: no branch.
    if then_code == els_code {
        let mut out = then;
        give_ops(&mut out, ops);
        return out;
    }
    // `if a { if b { T } else { E } } else { E }` → `if a && b { T } else { E }`.
    if let [
        Stmt::If {
            cond: inner,
            ops: inner_ops,
            then: t2,
            els: e2,
        },
    ] = then_labels_dropped(&then).as_slice()
        && shape_text(e2) == els_code
    {
        ops.extend(inner_ops);
        let cond = Expr::And(Box::new(cond), Box::new(inner.clone()));
        return simplify_if(cond, ops, t2.clone(), els);
    }
    // `if a { T } else { if b { T } else { E } }` → `if a || b { T } else { E }`.
    if let [
        Stmt::If {
            cond: inner,
            ops: inner_ops,
            then: t2,
            els: e2,
        },
    ] = then_labels_dropped(&els).as_slice()
        && shape_text(t2) == then_code
    {
        ops.extend(inner_ops);
        let cond = Expr::Or(Box::new(cond), Box::new(inner.clone()));
        return simplify_if(cond, ops, then, e2.clone());
    }
    // Arms that only assign one variable: a value.
    if let (Some((lhs_a, rhs_a, ops_a)), Some((lhs_b, rhs_b, ops_b))) =
        (assignment(&then), assignment(&els))
        && lhs_a == lhs_b
    {
        ops.extend(ops_a);
        ops.extend(ops_b);
        let (keyword, lhs) = match lhs_a.strip_prefix("let mut ") {
            Some(rest) => ("let mut ", rest.to_string()),
            // A merge's variable is set only here.
            None if is_merge_var(&lhs_a) => ("let ", lhs_a),
            None => ("", lhs_a),
        };
        return vec![Stmt::Line {
            text: format!(
                "{keyword}{lhs} = if {} {{ {rhs_a} }} else {{ {rhs_b} }};",
                cond.print()
            ),
            ops,
        }];
    }
    // An arm that jumps away needs no `else`.
    if diverges(&then) && !els.is_empty() {
        let mut out = vec![Stmt::If {
            cond,
            ops,
            then,
            els: Vec::new(),
        }];
        out.extend(els);
        return out;
    }
    if diverges(&els) && !then.is_empty() {
        let mut out = vec![Stmt::If {
            cond: cond.negate(),
            ops,
            then: els,
            els: Vec::new(),
        }];
        out.extend(then);
        return out;
    }
    // Only an else: the negated condition.
    if then.iter().all(|s| matches!(s, Stmt::Label { .. })) && !els.is_empty() {
        return vec![Stmt::If {
            cond: cond.negate(),
            ops,
            then: els,
            els: then,
        }];
    }
    vec![Stmt::If {
        cond,
        ops,
        then,
        els,
    }]
}

fn then_labels_dropped(stmts: &[Stmt]) -> Vec<Stmt> {
    stmts
        .iter()
        .filter(|s| !matches!(s, Stmt::Label { .. }))
        .cloned()
        .collect()
}

/// Whether `name` is a merge block's argument (`x0`, `x1`, ...).
fn is_merge_var(name: &str) -> bool {
    name.strip_prefix('x')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// An arm that is one assignment `lhs = rhs;`: (lhs, rhs, ops).
fn assignment(stmts: &[Stmt]) -> Option<(String, String, Vec<u32>)> {
    let lines = then_labels_dropped(stmts);
    let [Stmt::Line { text, ops }] = lines.as_slice() else {
        return None;
    };
    let body = text.strip_suffix(';')?;
    let (lhs, rhs) = body.split_once(" = ")?;
    if lhs.contains('(')
        || lhs.contains('[')
        || lhs.starts_with("let ") && !lhs.starts_with("let mut ")
    {
        return None;
    }
    Some((lhs.to_string(), rhs.to_string(), ops.clone()))
}

// ---- Repetition ----

/// Runs of statements that repeat with numbers stepping evenly (as unrolled
/// or element-by-element code does), written once as a loop over `k`.
fn compress_runs(stmts: Vec<Stmt>) -> Vec<Stmt> {
    let mut stmts: Vec<Stmt> = stmts
        .into_iter()
        .map(|s| match s {
            Stmt::If {
                cond,
                ops,
                then,
                els,
            } => Stmt::If {
                cond,
                ops,
                then: compress_runs(then),
                els: compress_runs(els),
            },
            Stmt::Loop {
                head,
                ops,
                body,
                index,
            } => Stmt::Loop {
                head,
                ops,
                body: compress_runs(body),
                index,
            },
            other => other,
        })
        .collect();
    // Labels nobody jumps to would break runs; they carry no text here.
    stmts.retain(|s| !matches!(s, Stmt::Label { .. }) || true);
    let mut out: Vec<Stmt> = Vec::new();
    let mut i = 0;
    while i < stmts.len() {
        if let Some((period, repeats)) = run_at(&stmts, i) {
            let lines: Vec<(&str, &Vec<u32>)> = stmts[i..i + period * repeats]
                .iter()
                .filter_map(|s| match s {
                    Stmt::Line { text, ops } => Some((text.as_str(), ops)),
                    _ => None,
                })
                .collect();
            let mut ops: Vec<u32> = lines.iter().flat_map(|(_, o)| o.iter().copied()).collect();
            ops.sort_unstable();
            ops.dedup();
            let body: Vec<String> = (0..period)
                .map(|r| {
                    let first = split_numbers(lines[r].0);
                    let second = split_numbers(lines[period + r].0);
                    let mut text = String::new();
                    for (k, (piece, number)) in first.iter().enumerate() {
                        text.push_str(piece);
                        if let Some(a) = number {
                            let b = second[k].1.expect("same template");
                            let step = b - a;
                            if step == 0 {
                                text.push_str(&a.to_string());
                            } else {
                                let term = if step == 1 {
                                    "k".to_string()
                                } else {
                                    format!("{step}*k")
                                };
                                let value = if *a == 0 {
                                    term
                                } else {
                                    format!("{a} + {term}")
                                };
                                // A number in a name: `vr{50 + 2*k}`.
                                if piece.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                                {
                                    text.push_str(&format!("{{{value}}}"));
                                } else {
                                    text.push_str(&value);
                                }
                            }
                        }
                    }
                    text
                })
                .collect();
            out.push(Stmt::Line {
                text: format!("for k in 0..{repeats} {{ {} }}", body.join(" ")),
                ops,
            });
            i += period * repeats;
        } else {
            out.push(stmts[i].clone());
            i += 1;
        }
    }
    out
}

/// Text and the integer after each piece (in names too: `vr50`).
fn split_numbers(text: &str) -> Vec<(String, Option<i64>)> {
    let mut out = Vec::new();
    let mut piece = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_digit() {
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            let digits: String = chars[i..j].iter().collect();
            match digits.parse::<i64>() {
                Ok(n) => {
                    out.push((std::mem::take(&mut piece), Some(n)));
                }
                Err(_) => piece.push_str(&digits),
            }
            i = j;
        } else {
            piece.push(c);
            i += 1;
        }
    }
    out.push((piece, None));
    out
}

const MIN_REPEATS: usize = 4;

/// A statement's text as pieces, each with the number after it.
type Template = Vec<(String, Option<i64>)>;

/// A run starting at `i`: its period (in statements) and repeats.
fn run_at(stmts: &[Stmt], i: usize) -> Option<(usize, usize)> {
    let text = |k: usize| match stmts.get(k) {
        Some(Stmt::Line { text, .. }) if !text.starts_with("for k in") => Some(text.as_str()),
        _ => None,
    };
    for period in 1..=3 {
        let templates: Option<Vec<Template>> = (0..period)
            .map(|r| text(i + r).map(split_numbers))
            .collect();
        let Some(templates) = templates else {
            continue;
        };
        if templates.iter().all(|t| t.iter().all(|(_, n)| n.is_none())) {
            continue;
        }
        // Steps from the first repeat to the second.
        let second: Option<Vec<Template>> = (0..period)
            .map(|r| text(i + period + r).map(split_numbers))
            .collect();
        let Some(second) = second else {
            continue;
        };
        let same_shape = |a: &[(String, Option<i64>)], b: &[(String, Option<i64>)]| {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((pa, na), (pb, nb))| pa == pb && na.is_some() == nb.is_some())
        };
        if !(0..period).all(|r| same_shape(&templates[r], &second[r])) {
            continue;
        }
        let mut repeats = 2;
        loop {
            let ok = (0..period).all(|r| {
                let Some(t) = text(i + repeats * period + r).map(split_numbers) else {
                    return false;
                };
                same_shape(&templates[r], &t)
                    && t.iter()
                        .zip(&templates[r])
                        .zip(&second[r])
                        .all(|((cur, a), b)| match (cur.1, a.1, b.1) {
                            (Some(c), Some(x), Some(y)) => c == x + (y - x) * repeats as i64,
                            _ => true,
                        })
            });
            if !ok {
                break;
            }
            repeats += 1;
        }
        if repeats >= MIN_REPEATS {
            return Some((period, repeats));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str) -> Stmt {
        Stmt::Line {
            text: text.into(),
            ops: vec![],
        }
    }

    #[test]
    fn repeated_statements_become_one_loop() {
        let stmts: Vec<Stmt> = (0..8)
            .flat_map(|k| {
                [
                    line(&format!("vr{} = 0;", 50 + 2 * k)),
                    line(&format!("mem32[sp + {}] = vr{};", 4 * k, 50 + 2 * k)),
                ]
            })
            .collect();
        let out = compress_runs(stmts);
        assert_eq!(out.len(), 1);
        let Stmt::Line { text, .. } = &out[0] else {
            panic!()
        };
        assert_eq!(
            text,
            "for k in 0..8 { vr{50 + 2*k} = 0; mem32[sp + 4*k] = vr{50 + 2*k}; }"
        );
    }

    #[test]
    fn arms_that_assign_become_a_value() {
        let x = Expr::Name("x".into());
        let out = simplify_if(
            Expr::cmp(CmpOp::Lt, x.clone(), Expr::Int(3)),
            vec![],
            vec![line("t = a[x];")],
            vec![line("t = 0;")],
        );
        assert_eq!(shape_text(&out), "t = if x < 3 { a[x] } else { 0 };\n");
    }

    #[test]
    fn nested_branches_sharing_an_arm_become_and() {
        let a = Expr::cmp(CmpOp::Lt, Expr::Name("i".into()), Expr::Name("n".into()));
        let b = Expr::cmp(CmpOp::Lt, Expr::Name("k".into()), Expr::Name("n".into()));
        let out = simplify_if(
            a,
            vec![],
            vec![Stmt::If {
                cond: b,
                ops: vec![],
                then: vec![line("t = a[k];")],
                els: vec![line("t = 0;")],
            }],
            vec![line("t = 0;")],
        );
        assert_eq!(
            shape_text(&out),
            "t = if i < n && k < n { a[k] } else { 0 };\n"
        );
    }
}
