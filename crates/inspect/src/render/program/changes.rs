//! The changes view: what the pass between two snapshots did, function by
//! function. Ops are followed across the pass by the ids the compiler
//! stamps on them (`*_op_id`, and `*_derived_from` on the ops a pass makes
//! from another): an op found in both is kept (and moved, when it is in
//! another loop now: hoisted out of loops, or sunk into them), an op only
//! before is removed (or rewritten into the ops derived from it), an op only
//! after is new. Snapshots without ids are compared by how many ops of each
//! kind they have.

use std::collections::{BTreeMap, HashMap};

use super::code::{Stmt, decompile, short_block_label};
use super::views::{ProgramView, Writer, function_entries, head_text};
use super::{Cfg, Function, functions, sem};
use crate::render::Ir;

/// What the pass from `before` to `after` changed, in the function named
/// `symbol` or in all.
pub fn changes_view(after: &Ir, before: Option<&Ir>, symbol: Option<&str>) -> ProgramView {
    let funcs = functions(after);
    let entries = function_entries(after, &funcs);
    let Some(before) = before else {
        return ProgramView {
            functions: entries,
            text: String::new(),
            lines: Vec::new(),
            note: Some("The first snapshot: no pass before it.".into()),
        };
    };
    let old_funcs: HashMap<String, Function> = functions(before)
        .into_iter()
        .map(|f| (f.symbol.clone(), f))
        .collect();
    let mut w = Writer::new(after);
    let mut unchanged = Vec::new();
    let mut shown = 0;
    for f in super::views::chosen(&funcs, symbol) {
        let old = old_funcs.get(&f.symbol);
        let diff = FunctionDiff::new(after, f, before, old);
        if diff.is_empty() {
            unchanged.push(sem::demangle(&f.symbol));
            continue;
        }
        if shown > 0 {
            w.line(0, "", &[]);
        }
        shown += 1;
        diff.write(&mut w);
    }
    if symbol.is_none() {
        let removed: Vec<String> = old_funcs
            .keys()
            .filter(|s| !funcs.iter().any(|f| &f.symbol == *s))
            .map(|s| sem::demangle(s))
            .collect();
        if !removed.is_empty() {
            w.line(0, "", &[]);
            w.line(
                0,
                &format!("// removed functions: {}", removed.join(", ")),
                &[],
            );
        }
    }
    if !unchanged.is_empty() {
        if shown > 0 {
            w.line(0, "", &[]);
        }
        let text = if unchanged.len() > 12 {
            format!("{} functions", unchanged.len())
        } else {
            unchanged.join(", ")
        };
        w.line(0, &format!("// unchanged: {text}"), &[]);
    }
    let (text, lines) = w.finish();
    ProgramView {
        functions: entries,
        text,
        lines,
        note: None,
    }
}

/// Where an op is: its loop nest depth and innermost loop's header.
#[derive(Clone, Debug, PartialEq)]
struct Place {
    depth: usize,
    header: Option<String>,
}

struct Side<'a> {
    ir: &'a Ir,
    /// The function's ops, top level, in block order.
    ops: Vec<u32>,
    places: HashMap<u32, Place>,
    /// The statement of the rebuilt code each op is part of.
    statements: HashMap<u32, String>,
    blocks: usize,
    loops: usize,
}

impl<'a> Side<'a> {
    fn new(ir: &'a Ir, f: &Function) -> Side<'a> {
        let cfg = Cfg::of(ir, f.body);
        let model = ir.model();
        let mut ops = Vec::new();
        let mut places = HashMap::new();
        for (b, &block) in cfg.blocks.iter().enumerate() {
            let place = match cfg.innermost[b] {
                Some(l) => Place {
                    depth: cfg.loops[l].depth,
                    header: Some(short_block_label(
                        &ir.block_label(cfg.blocks[cfg.loops[l].header]),
                    )),
                },
                None => Place {
                    depth: 0,
                    header: None,
                },
            };
            for &op in &model.blocks[block as usize].ops {
                ops.push(op);
                places.insert(op, place.clone());
            }
        }
        let code = decompile(ir, f);
        let mut statements = HashMap::new();
        statements_of(&code.body, &mut statements);
        Side {
            ir,
            ops,
            places,
            statements,
            blocks: cfg.len(),
            loops: cfg.loops.len(),
        }
    }

    fn opid(&self, op: u32) -> &str {
        &self.ir.model().ops[op as usize].opid
    }

    /// The id stamped on `op`, and the id of the op it was derived from.
    fn ids(&self, op: u32) -> (Option<&str>, Option<&str>) {
        let info = &self.ir.model().ops[op as usize];
        let find = |suffix: &str| {
            info.attrs
                .iter()
                .find(|a| a.key.ends_with(suffix))
                .map(|a| a.text.as_str())
        };
        (find("_op_id"), find("_derived_from"))
    }

    /// How `op` reads: the statement it is part of, else its IR.
    fn describe(&self, op: u32) -> String {
        match self.statements.get(&op) {
            Some(s) => s.clone(),
            None => {
                let line = self.ir.op_first_line(op);
                without_marker(&line)
            }
        }
    }
}

fn statements_of(stmts: &[Stmt], out: &mut HashMap<u32, String>) {
    for s in stmts {
        match s {
            Stmt::Line { text, ops } => {
                for &op in ops {
                    out.entry(op).or_insert_with(|| text.clone());
                }
            }
            Stmt::If {
                cond,
                ops,
                then,
                els,
            } => {
                let text = format!("if {}", cond.print());
                for &op in ops {
                    out.entry(op).or_insert_with(|| text.clone());
                }
                statements_of(then, out);
                statements_of(els, out);
            }
            Stmt::Loop {
                head, ops, body, ..
            } => {
                let text = head_text(head);
                for &op in ops {
                    out.entry(op).or_insert_with(|| text.clone());
                }
                statements_of(body, out);
            }
            Stmt::Label { .. } => {}
        }
    }
}

/// A line of IR without its trailing location marker (` !12`) or `;`.
fn without_marker(text: &str) -> String {
    let body = text.trim().trim_end_matches(';').trim_end();
    match body.rsplit_once(" !") {
        Some((head, digits))
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            head.trim_end().to_string()
        }
        _ => body.to_string(),
    }
}

/// Where moved ops were and are: (depth, loop header) before, then after.
type MoveKey = (usize, Option<String>, usize, Option<String>);

struct Moved {
    from: Place,
    to: Place,
    ops: Vec<u32>,
}

struct FunctionDiff<'a> {
    name: String,
    op: u32,
    after: Side<'a>,
    before: Option<Side<'a>>,
    /// Op count by kind, before and after.
    counts: BTreeMap<String, (usize, usize)>,
    moved: Vec<Moved>,
    /// Ops only before: (before's op, the ops after derived from it).
    removed: Vec<(u32, Vec<u32>)>,
    /// Whether the ops carry ids to follow them by.
    tracked: bool,
}

impl<'a> FunctionDiff<'a> {
    fn new(
        after_ir: &'a Ir,
        f: &Function,
        before_ir: &'a Ir,
        old: Option<&Function>,
    ) -> FunctionDiff<'a> {
        let after = Side::new(after_ir, f);
        let before = old.map(|o| Side::new(before_ir, o));
        let mut counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for &op in &after.ops {
            counts.entry(after.opid(op).to_string()).or_default().1 += 1;
        }
        if let Some(b) = &before {
            for &op in &b.ops {
                counts.entry(b.opid(op).to_string()).or_default().0 += 1;
            }
        }
        let mut diff = FunctionDiff {
            name: sem::demangle(&f.symbol),
            op: f.op,
            after,
            before,
            counts,
            moved: Vec::new(),
            removed: Vec::new(),
            tracked: false,
        };
        diff.follow_ids();
        diff
    }

    fn follow_ids(&mut self) {
        let Some(before) = &self.before else {
            return;
        };
        let after_ids: HashMap<&str, u32> = self
            .after
            .ops
            .iter()
            .filter_map(|&op| self.after.ids(op).0.map(|id| (id, op)))
            .collect();
        let before_ids: HashMap<&str, u32> = before
            .ops
            .iter()
            .filter_map(|&op| before.ids(op).0.map(|id| (id, op)))
            .collect();
        // Ops after carry ids, or the ids of the ops they were made from (a
        // lowering to another dialect makes every op anew).
        let derived_after = self
            .after
            .ops
            .iter()
            .any(|&op| self.after.ids(op).1.is_some());
        if before_ids.is_empty() || (after_ids.is_empty() && !derived_after) {
            return;
        }
        self.tracked = true;
        let mut derived: HashMap<&str, Vec<u32>> = HashMap::new();
        for &op in &self.after.ops {
            if let (None, Some(from)) = self.after.ids(op) {
                derived.entry(from).or_default().push(op);
            }
        }
        let mut moved: BTreeMap<MoveKey, Vec<u32>> = BTreeMap::new();
        for (&id, &op) in &after_ids {
            if let Some(&old) = before_ids.get(id) {
                let (from, to) = (&before.places[&old], &self.after.places[&op]);
                if from != to {
                    moved
                        .entry((from.depth, from.header.clone(), to.depth, to.header.clone()))
                        .or_default()
                        .push(op);
                }
            }
        }
        self.moved = moved
            .into_iter()
            .map(|((fd, fh, td, th), mut ops)| {
                ops.sort_unstable();
                Moved {
                    from: Place {
                        depth: fd,
                        header: fh,
                    },
                    to: Place {
                        depth: td,
                        header: th,
                    },
                    ops,
                }
            })
            .collect();
        for &old in &before.ops {
            let Some(id) = before.ids(old).0 else {
                continue;
            };
            if !after_ids.contains_key(id) {
                self.removed
                    .push((old, derived.get(id).cloned().unwrap_or_default()));
            }
        }
        // (Ops with no id of their own cannot be told apart from the ones
        // before; the counts by kind show what was added.)
    }

    fn is_empty(&self) -> bool {
        self.before.is_some()
            && self.counts.values().all(|(b, a)| b == a)
            && self.moved.is_empty()
            && self.removed.is_empty()
    }

    fn write(&self, w: &mut Writer) {
        let after_ops = self.after.ops.len();
        let Some(before) = &self.before else {
            let open = w.line(
                0,
                &format!("{}: new function, {after_ops} ops", self.name),
                &[self.op],
            );
            w.close(open);
            return;
        };
        let open = w.line(
            0,
            &format!(
                "{}: {} → {after_ops} ops · {} → {} blocks · {} → {} loops",
                self.name,
                before.ops.len(),
                before.blocks,
                self.after.blocks,
                before.loops,
                self.after.loops
            ),
            &[self.op],
        );
        // Kinds whose count changed.
        let mut deltas: Vec<(i64, &str)> = self
            .counts
            .iter()
            .filter(|(_, (b, a))| b != a)
            .map(|(k, (b, a))| (*a as i64 - *b as i64, k.as_str()))
            .collect();
        deltas.sort_by(|x, y| y.0.abs().cmp(&x.0.abs()).then(x.1.cmp(y.1)));
        if !deltas.is_empty() {
            let text: Vec<String> = deltas
                .iter()
                .take(10)
                .map(|(d, k)| format!("{}{} {k}", if *d > 0 { "+" } else { "−" }, d.abs()))
                .collect();
            let more = if deltas.len() > 10 {
                format!(" · … {} more kinds", deltas.len() - 10)
            } else {
                String::new()
            };
            w.line(1, &format!("ops    {}{more}", text.join(" · ")), &[]);
        }
        if !self.tracked {
            w.line(1, "// the ops carry no ids to follow them by", &[]);
        }
        for m in &self.moved {
            let verb = match m.to.depth.cmp(&m.from.depth) {
                std::cmp::Ordering::Less => "hoisted",
                std::cmp::Ordering::Greater => "sunk",
                std::cmp::Ordering::Equal => "moved",
            };
            let place = |p: &Place| match &p.header {
                Some(h) => format!("loop {h}"),
                None => "the function's top".to_string(),
            };
            let head = format!(
                "{verb} {} op{} from {} into {}",
                m.ops.len(),
                if m.ops.len() == 1 { "" } else { "s" },
                place(&m.from),
                place(&m.to)
            );
            self.list(w, &head, &m.ops, &self.after);
        }
        let rewritten: Vec<&(u32, Vec<u32>)> =
            self.removed.iter().filter(|(_, d)| !d.is_empty()).collect();
        let dropped: Vec<u32> = self
            .removed
            .iter()
            .filter(|(_, d)| d.is_empty())
            .map(|(o, _)| *o)
            .collect();
        if !rewritten.is_empty() {
            let into: usize = rewritten.iter().map(|(_, d)| d.len()).sum();
            let open = w.line(
                1,
                &format!(
                    "rewrote {} op{} into {into}",
                    rewritten.len(),
                    if rewritten.len() == 1 { "" } else { "s" }
                ),
                &rewritten
                    .iter()
                    .flat_map(|(_, d)| d.iter().copied())
                    .collect::<Vec<_>>(),
            );
            // By the statement rewritten: what it became.
            let mut groups: Vec<(String, Vec<u32>)> = Vec::new();
            for (old, new) in &rewritten {
                let text = before.describe(*old);
                match groups.iter_mut().find(|(t, _)| *t == text) {
                    Some((_, ops)) => ops.extend(new.iter().copied()),
                    None => groups.push((text, new.clone())),
                }
            }
            for (text, new) in groups.iter().take(12) {
                let mut seen: Vec<(String, Vec<u32>)> = Vec::new();
                // Ops no statement stands for (constants written where they
                // are used) are part of the statements using them.
                for &n in new
                    .iter()
                    .filter(|&&n| self.after.statements.contains_key(&n))
                {
                    let t = self.after.describe(n);
                    match seen.iter_mut().find(|(s, _)| *s == t) {
                        Some((_, ops)) => ops.push(n),
                        None => seen.push((t, vec![n])),
                    }
                }
                let inner = w.line(2, &format!("{text}  → {} ops", new.len()), new);
                for (t, ops) in seen.iter().take(3) {
                    w.line(3, &format!("→ {t}"), ops);
                }
                if seen.len() > 3 {
                    w.line(3, &format!("→ … {} more statements", seen.len() - 3), &[]);
                }
                w.close(inner);
            }
            if groups.len() > 12 {
                w.line(2, &format!("… {} more", groups.len() - 12), &[]);
            }
            w.close(open);
        }
        if !dropped.is_empty() {
            let head = format!(
                "removed {} op{}",
                dropped.len(),
                if dropped.len() == 1 { "" } else { "s" }
            );
            self.list(w, &head, &dropped, before);
        }
        w.line(0, "", &[]);
        w.close(open);
    }

    /// A heading and the statements of `ops` (each once).
    fn list(&self, w: &mut Writer, head: &str, ops: &[u32], side: &Side) {
        let navigable = std::ptr::eq(side, &self.after);
        let open = w.line(1, head, if navigable { ops } else { &[] });
        let mut seen: Vec<String> = Vec::new();
        let mut groups: Vec<(String, Vec<u32>)> = Vec::new();
        for &op in ops {
            let text = side.describe(op);
            match seen.iter().position(|t| *t == text) {
                Some(k) => groups[k].1.push(op),
                None => {
                    seen.push(text.clone());
                    groups.push((text, vec![op]));
                }
            }
        }
        for (text, group) in groups.iter().take(16) {
            let count = if group.len() > 1 {
                format!("  // {} ops", group.len())
            } else {
                String::new()
            };
            w.line(
                2,
                &format!("{text}{count}"),
                if navigable { group } else { &[] },
            );
        }
        if groups.len() > 16 {
            w.line(2, &format!("… {} more", groups.len() - 16), &[]);
        }
        w.close(open);
    }
}
