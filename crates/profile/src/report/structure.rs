//! Summarize direct function bodies one operation at a time. Keep only
//! per-symbol and per-opcode counts for a pair of neighboring snapshots.
use crate::ir;
use anyhow::Result;
use pliron_db::{EdgeKind, NodeId, NodeKind, Snapshot};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Clone, Serialize, Default)]
pub struct Size {
    pub lines: u32,
    pub bytes: u64,
    pub indexed: bool,
    pub functions: u64,
    pub blocks: u64,
    pub operations: u64,
}

#[derive(Serialize)]
pub struct Change {
    pub name: String,
    pub before: Option<u64>,
    pub after: u64,
    pub previous_line: Option<u32>,
    pub line: Option<u32>,
}

#[derive(Serialize)]
pub struct Structure {
    pub before: Option<Size>,
    pub after: Size,
    pub functions: Vec<Change>,
    pub opcodes: Vec<Change>,
}

#[derive(Default)]
struct Tally {
    count: u64,
    line: Option<u32>,
}
type Counts = BTreeMap<String, Tally>;

fn changes(old: Option<Counts>, current: Counts, limit: usize) -> Vec<Change> {
    let comparing = old.is_some();
    let mut old = old.unwrap_or_default();
    let mut rows = Vec::new();
    for (name, now) in current {
        let prev = old.remove(&name);
        let n = prev.as_ref().map_or(0, |v| v.count);
        if comparing && prev.is_some() && n == now.count {
            continue;
        }
        rows.push(Change {
            name,
            before: comparing.then_some(n),
            after: now.count,
            previous_line: prev.and_then(|v| v.line),
            line: now.line,
        });
    }
    for (name, prev) in old {
        rows.push(Change {
            name,
            before: Some(prev.count),
            after: 0,
            previous_line: prev.line,
            line: None,
        });
    }
    rows.sort_by_key(|c| std::cmp::Reverse(c.after.abs_diff(c.before.unwrap_or(0))));
    rows.truncate(limit);
    rows
}

#[derive(Default)]
struct CountsByName {
    size: Size,
    functions: Counts,
    opcodes: Counts,
}

impl CountsByName {
    fn op(&mut self, symbol: &str, name: &str, line: Option<u32>) {
        self.size.operations += 1;
        self.functions.get_mut(symbol).unwrap().count += 1;
        let by_name = self.opcodes.entry(name.into()).or_default();
        by_name.count += 1;
        if by_name.line.is_none() {
            by_name.line = line;
        }
    }

    fn read(s: &Snapshot) -> Result<Self> {
        let summary = s.summary();
        let mut out = Self::default();
        out.size.bytes = summary.bytes;
        out.size.lines = summary.lines;
        out.size.indexed = summary.ops != 0;
        if out.size.indexed {
            for i in 0..summary.ops {
                let id = NodeId::Operation(i);
                let NodeKind::Operation {
                    symbol: Some(symbol),
                    name,
                    location,
                    ..
                } = s.node(id)?.kind
                else {
                    continue;
                };
                if !name.ends_with(".func") {
                    continue;
                }
                out.size.functions += 1;
                out.functions.entry(symbol.clone()).or_insert(Tally {
                    line: location.map(|p| p.0),
                    count: 0,
                });
                for region in s.edges(id, EdgeKind::Region)? {
                    for block in s.edges(region?, EdgeKind::Block)? {
                        out.size.blocks += 1;
                        for op in s.edges(block?, EdgeKind::Operation)? {
                            if let NodeKind::Operation { name, location, .. } = s.node(op?)?.kind {
                                out.op(&symbol, &name, location.map(|p| p.0));
                            }
                        }
                    }
                }
            }
        } else {
            let mut current = None;
            for line in 1..=summary.lines {
                let raw = s.line(line)?;
                let text = raw.trim_start();
                if text.is_empty() {
                    continue;
                }
                let indent = raw.len() - text.len();
                if let Some(name) = ir::function_name(text) {
                    out.size.functions += 1;
                    out.functions.entry(name.into()).or_insert(Tally {
                        line: Some(line),
                        count: 0,
                    });
                    current = Some((name.to_string(), indent, None));
                    continue;
                }
                let Some((symbol, base, block)) = &mut current else {
                    continue;
                };
                if indent <= *base && !text.starts_with('{') {
                    current = None;
                    continue;
                }
                if text.starts_with('^') {
                    out.size.blocks += 1;
                    *block = Some(indent);
                } else if block.is_some_and(|b| indent > b)
                    && let Some(name) = ir::body_opcode(text)
                {
                    out.op(symbol, name, Some(line));
                }
            }
        }
        Ok(out)
    }
}

impl Structure {
    pub(super) fn compare(
        previous: Option<&Snapshot>,
        current: &Snapshot,
        limit: usize,
    ) -> Result<Self> {
        let after = CountsByName::read(current)?;
        // Several passes can share one immutable snapshot. Attribution is
        // still per pass, but the body counts only need one traversal.
        if previous.is_some_and(|old| old.id() == current.id()) {
            return Ok(Self {
                before: Some(after.size.clone()),
                after: after.size,
                functions: Vec::new(),
                opcodes: Vec::new(),
            });
        }
        let before = previous.map(CountsByName::read).transpose()?;
        let (size, functions, opcodes) = match before {
            Some(old) => (Some(old.size), Some(old.functions), Some(old.opcodes)),
            None => (None, None, None),
        };
        Ok(Self {
            before: size,
            after: after.size,
            functions: changes(functions, after.functions, limit),
            opcodes: changes(opcodes, after.opcodes, limit),
        })
    }
}
