//! Project only the identities and lowering metadata needed by the backward
//! rules. Indexed snapshots use the immutable graph. Old Crabbit text dumps
//! have no graph, but retain the same outlined ll.* attributes.
use super::*;
use pliron_db::Snapshot;
use std::{collections::HashSet, ops::Range};

pub type Metrics = BTreeMap<String, f64>;
pub type Functions = HashMap<String, Function>;

#[derive(Default)]
pub struct Op {
    pub node: Option<u32>,
    pub name: String,
    pub line: u32,
    pub col: u32,
    pub id: Option<i64>,
    pub derived: Option<i64>,
    pub call: Option<i64>,
    pub many: Vec<i64>,
    pub cost: Metrics,
    pub target: Option<String>,
    pub other: Option<String>,
    reference: Option<u32>,
}

impl Op {
    fn new(name: &str, line: u32, col: u32, text: &str) -> Self {
        let label = |key: &str| {
            text.split_once(key)
                .and_then(|(_, s)| s.split([',', ' ', '\n', ';']).next())
                .map(String::from)
        };
        let mut op = Self {
            name: name.into(),
            line,
            col,
            target: label("target=^"),
            other: label("else=^"),
            reference: text
                .rsplit_once(" !")
                .and_then(|(_, num)| num.trim().trim_end_matches(';').parse().ok()),
            ..Default::default()
        };
        op.attributes(text);
        op
    }
    fn attributes(&mut self, text: &str) {
        let num = |key: &str| {
            text.split_once(key)
                .and_then(|(_, s)| s.split([',', ']', ' ', ';', '\n']).next()?.parse().ok())
        };
        self.id = num("ll.op_id ").or(self.id);
        self.derived = num("ll.derived_from ").or(self.derived);
        self.call = num("ll.inlined_from ").or(self.call);
        if let Some((_, rest)) = text.split_once("ll.derived_from_many [")
            && let Some((list, _)) = rest.split_once(']')
        {
            self.many = list
                .split(',')
                .filter_map(|n| n.trim().parse().ok())
                .collect();
            self.many.sort_unstable();
            self.many.dedup();
        }
    }
    pub fn sources(&self) -> &[i64] {
        if !self.many.is_empty() {
            &self.many
        } else {
            self.derived
                .as_ref()
                .or(self.call.as_ref())
                .or(self.id.as_ref())
                .map_or(&[], std::slice::from_ref)
        }
    }
    pub fn bytes(&self, next: Option<&str>) -> Result<u64> {
        ensure!(
            self.name.starts_with("aarch64."),
            "need explicit byte ranges for {}",
            self.name
        );
        let taken = self.target.as_deref().is_some_and(|s| Some(s) == next);
        let fallthrough = self.other.as_deref().is_some_and(|s| Some(s) == next);
        Ok(match self.name.as_str() {
            "aarch64.adr_literal" | "aarch64.adr_function" => 12,
            "aarch64.tlsdesc_call" => 16,
            "aarch64.b" | "aarch64.b_unwind" => {
                ensure!(self.target.is_some(), "missing branch target");
                if taken { 0 } else { 4 }
            }
            "aarch64.b_cond" | "aarch64.cbnz" => {
                ensure!(
                    self.target.is_some() && self.other.is_some(),
                    "missing branch targets"
                );
                if fallthrough || (taken && self.name == "aarch64.b_cond") {
                    4
                } else {
                    8
                }
            }
            _ => 4,
        })
    }
}

pub struct Function {
    pub ops: Vec<Op>, // element zero is the function itself
    pub blocks: Vec<(String, Range<usize>)>,
    pub digest: Sha256,
}
impl Function {
    fn new(head: Op) -> Self {
        Self {
            ops: vec![head],
            blocks: vec![],
            digest: Sha256::new(),
        }
    }
    fn block(&mut self, name: String) {
        let i = self.ops.len();
        self.blocks.push((name, i..i));
    }
    fn add(&mut self, op: Op) {
        if let Some((_, range)) = self.blocks.last_mut() {
            self.ops.push(op);
            range.end = self.ops.len();
        }
    }
    pub fn level_executions(&mut self) {
        for (_, range) in &self.blocks {
            if let Some(n) = self.ops[range.clone()]
                .iter()
                .filter_map(|o| o.cost.get("executions").copied())
                .reduce(f64::max)
            {
                for op in &mut self.ops[range.clone()] {
                    op.cost.insert("executions".into(), n);
                }
            }
        }
    }
}

pub fn symbols(s: &Snapshot, image: &Image) -> Result<HashSet<String>> {
    let mut names = HashSet::new();
    if s.summary().ops > 0 {
        for (_, name) in image.symbols.values() {
            if s.lookup_symbol(name)?.next().transpose()?.is_some() {
                names.insert(name.clone());
            }
        }
    } else {
        for line in 1..=s.summary().lines {
            let row = s.line(line)?;
            if let Some(name) = function_name(row.trim_start()) {
                names.insert(name.to_owned());
            }
        }
    }
    Ok(names)
}

pub(super) fn function_name(text: &str) -> Option<&str> {
    if !text.split_whitespace().next()?.ends_with(".func") {
        return None;
    }
    text.split_once('@')?.1.split([' ', ':', '(', '\n']).next()
}

pub fn read(snapshot: &Snapshot, names: &HashSet<String>) -> Result<Functions> {
    if snapshot.summary().ops == 0 {
        return text(snapshot, names);
    }
    let mut functions = Functions::new();
    for name in names {
        for id in snapshot.lookup_symbol(name)? {
            let id = id?;
            let info = snapshot.op(id)?;
            if info.regions.is_empty() {
                continue;
            }
            let pos = info.pos.context("function missing source position")?;
            let mut f = Function::new(Op::new(&info.opid, pos.line, pos.column, ""));
            for r in info.regions {
                for b in snapshot.region(r)?.blocks {
                    let block = snapshot.block(b)?;
                    f.block(
                        block
                            .label
                            .unwrap_or_else(|| format!("#{b}"))
                            .trim_start_matches('^')
                            .to_owned(),
                    );
                    for id in block.ops {
                        let info = snapshot.op(id)?;
                        let pos = info.pos.context("operation missing source position")?;
                        let line = snapshot.line(pos.line)?;
                        let mut op = Op::new(&info.opid, pos.line, pos.column, &line);
                        op.node = Some(id);
                        for attr in info.attrs {
                            if !attr.truncated {
                                op.attributes(&attr.text);
                            }
                        }
                        f.add(op);
                    }
                }
            }
            if let Some(span) = snapshot.operation_span(id)? {
                snapshot.write_text(span, &mut f.digest)?;
            }
            ensure!(
                functions.insert(name.clone(), f).is_none(),
                "ambiguous symbol {name}"
            );
        }
    }
    Ok(functions)
}

fn text(s: &Snapshot, names: &HashSet<String>) -> Result<Functions> {
    let mut out = Functions::new();
    let mut current = None::<(String, usize)>;
    let mut refs: HashMap<u32, Vec<(String, usize)>> = HashMap::new();
    for line in 1..=s.summary().lines {
        let raw = s.line(line)?;
        let text = raw.trim_start();
        let indent = raw.len() - text.len();
        if let Some((id, attrs)) = text.strip_prefix('!').and_then(|s| s.split_once(" = "))
            && let Ok(id) = id.parse::<u32>()
        {
            if let Some(uses) = refs.remove(&id) {
                for (name, i) in uses {
                    out.get_mut(&name).unwrap().ops[i].attributes(attrs);
                }
            }
            continue;
        }
        if text.trim().is_empty() {
            continue;
        }
        if current
            .as_ref()
            .is_some_and(|(_, base)| indent <= *base && !text.starts_with('{'))
        {
            current = None;
        }
        let col = indent as u32 + 1;
        let first = text.split_whitespace().next().unwrap();
        if let Some(name) = function_name(text) {
            if names.contains(name) {
                let mut f = Function::new(Op::new(first, line, col, text));
                f.digest.update(text);
                ensure!(
                    out.insert(name.into(), f).is_none(),
                    "ambiguous symbol {name}"
                );
                current = Some((name.into(), indent));
            }
            continue;
        }
        let Some((name, _)) = &current else { continue };
        let f = out.get_mut(name).unwrap();
        f.digest.update(text);
        if let Some(label) = text.strip_prefix('^') {
            f.block(label.split(['(', ':', ' ']).next().unwrap().into());
            continue;
        }
        if f.blocks.is_empty() || text.starts_with(['[', '{', '}']) {
            continue;
        }
        let Some(opcode) = body_opcode(text) else {
            continue;
        };
        let op = Op::new(opcode, line, col, text);
        if let Some(id) = op.reference {
            refs.entry(id)
                .or_default()
                .push((name.clone(), f.ops.len()));
        }
        f.add(op);
    }
    ensure!(refs.is_empty(), "unresolved outlined operation attributes");
    Ok(out)
}

/// Recognize an operation in a Crabbit block without parsing its dialect.
pub(super) fn body_opcode(text: &str) -> Option<&str> {
    if text.starts_with(['[', '{', '}', '!', '^']) {
        return None;
    }
    let first = text.split_whitespace().next()?;
    let name = match text.split_once(" = ") {
        Some((lhs, rhs)) if !first.contains('.') || !lhs.contains(' ') => {
            rhs.split_whitespace().next()?
        }
        _ => first,
    }
    .trim_end_matches(';');
    (name.contains('.') && name.starts_with(|c: char| c.is_ascii_alphabetic())).then_some(name)
}
