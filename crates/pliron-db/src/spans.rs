//! Convert parser events into a source index. Events may arrive before the
//! model, in postorder, or interleaved with other events at identical offsets.
use anyhow::{Context, Result, ensure};
use redb::{ReadableTable, Table, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};

use crate::{
    EdgeKind, NodeId as Id, NodeKind as K, SourceSpan, Summary,
    graph::{Edges, Node},
    model::{Pos, Span, SpanKind},
    pages::{Encoder, Kind},
    source::{Lines, SpanWriter},
};

#[derive(Deserialize)]
pub(crate) struct LspPosition {
    line: u32,
    character: u32,
}
#[derive(Deserialize)]
pub(crate) struct LspRange {
    start: LspPosition,
    end: LspPosition,
}

#[derive(Serialize, Deserialize)]
enum Event {
    Semantic(Id),
    Syntax(K, Option<Id>),
}

// Sorting on disk keeps the working set independent of the number of spans.
// Outer spans precede inner spans sharing a start. Drop the scratch tree
// before publishing the snapshot.
type Order = (u64, u64, u8, u32);
pub(crate) const PENDING: TableDefinition<Order, &[u8]> = TableDefinition::new("pending_spans");

pub(crate) struct Events<'a> {
    table: Table<'a, Order, &'static [u8]>,
    next: u32,
    ranges: u32,
    spans: SpanWriter<'a>,
}

struct Scope {
    id: Id,
    end: u64,
    children: u32,
}

impl<'a> Events<'a> {
    pub fn new(tx: &'a WriteTransaction, snapshot: u64) -> Result<Self> {
        Ok(Self {
            table: tx.open_table(PENDING)?,
            next: 0,
            ranges: 0,
            spans: SpanWriter::new(tx, snapshot)?,
        })
    }

    fn stage(&mut self, span: SourceSpan, name: Option<SourceSpan>, event: Event) -> Result<()> {
        ensure!(span.start <= span.end, "reversed source span");
        if let Some(n) = name {
            ensure!(
                n.start <= n.end && span.contains(n),
                "name outside node span"
            );
        }
        let rank = match event {
            Event::Semantic(Id::Operation(_)) => 0,
            Event::Syntax(K::RegionSyntax { .. }, _) => 1,
            Event::Syntax(K::Attribute | K::Type { .. }, _) => 2,
            _ => 3,
        };
        let key = (span.start, !span.end, rank, self.next);
        self.next = self.next.checked_add(1).context("too many spans")?;
        self.table
            .insert(key, serde_json::to_vec(&(name, event))?.as_slice())?;
        Ok(())
    }

    pub fn lsp(&mut self, lines: &Lines, range: &Option<LspRange>) -> Result<()> {
        let op = self.ranges;
        self.ranges = op.checked_add(1).context("too many operation ranges")?;
        if let Some(range) = range {
            let byte = |p: &LspPosition| {
                lines.offset(
                    p.line.checked_add(1).context("invalid LSP line")?,
                    p.character,
                    true,
                )
            };
            let span = SourceSpan {
                start: byte(&range.start)?,
                end: byte(&range.end)?,
            };
            self.stage(span, None, Event::Semantic(Id::Operation(op)))?;
        }
        Ok(())
    }

    pub fn engine(&mut self, lines: &Lines, s: &Span) -> Result<()> {
        let byte = |p: Pos| {
            lines.offset(
                p.line,
                p.column.checked_sub(1).context("invalid scalar column")?,
                false,
            )
        };
        let start = byte(s.start)?;
        let mut end = byte(s.end)?;
        let mut name = None;
        use SpanKind::*;
        let event = match &s.kind {
            Op {
                op,
                name_start,
                name_end,
            } => {
                name = Some(SourceSpan {
                    start: byte(*name_start)?,
                    end: byte(*name_end)?,
                });
                Event::Semantic(Id::Operation(*op))
            }
            ResultDef { value } | BlockArgDef { value } => Event::Semantic(Id::Value(*value)),
            BlockLabel { block } => Event::Syntax(K::BlockLabel, Some(Id::Block(*block))),
            OperandUse { value } => Event::Syntax(K::Operand, Some(Id::Value(*value))),
            SuccessorUse { block } => Event::Syntax(K::Successor, Some(Id::Block(*block))),
            Attr { name_end } | Type { name_end, .. } => {
                name = Some(SourceSpan {
                    start,
                    end: byte(*name_end)?,
                });
                let kind = if let Type { text, .. } = &s.kind {
                    K::Type { text: text.clone() }
                } else {
                    K::Attribute
                };
                Event::Syntax(kind, None)
            }
            AttrKey => Event::Syntax(K::AttributeKey, None),
            Keyword => Event::Syntax(K::Keyword, None),
            Token { token_type } => Event::Syntax(
                K::Token {
                    token_type: token_type.clone(),
                },
                None,
            ),
            OpError => Event::Syntax(K::ParseError, None),
            Region { closed } => {
                // pliron-lsp reports the closing brace itself for regions.
                if *closed {
                    let after = lines.offset(s.end.line, s.end.column, false)?;
                    ensure!(after == end + 1, "invalid closing brace position");
                    end = after;
                }
                Event::Syntax(K::RegionSyntax { closed: *closed }, None)
            }
        };
        self.stage(SourceSpan { start, end }, name, event)
    }

    pub fn finish(
        mut self,
        summary: &Summary,
        pages: &mut Encoder,
        edges: &mut Edges,
    ) -> Result<()> {
        ensure!(
            self.ranges == 0 || self.ranges == summary.ops,
            "opRanges length differs from operation count"
        );
        let mut scopes: Vec<Scope> = Vec::new();
        for row in self.table.range(..)? {
            let (key, value) = row?;
            let (start, rev_end, _, _) = key.value();
            let end = !rev_end;
            let (name, event): (Option<SourceSpan>, Event) = serde_json::from_slice(value.value())?;
            while scopes.last().is_some_and(|s| s.end <= start || s.end < end) {
                scopes.pop();
            }
            let (id, container) = match event {
                Event::Semantic(id) => {
                    id.check(summary)?;
                    (id, matches!(id, Id::Operation(_)))
                }
                Event::Syntax(kind, target) => {
                    let container =
                        matches!(kind, K::Type { .. } | K::Attribute | K::RegionSyntax { .. });
                    let id = Id::Syntax(pages.count(Kind::Syntax));
                    let node = Node {
                        id,
                        parent: scopes.last().map(|s| s.id),
                        kind,
                        span: Some(SourceSpan { start, end }),
                        name_span: name,
                    };
                    pages.push(Kind::Syntax, &node)?;
                    if let Some(parent) = scopes.last_mut() {
                        edges.insert(parent.id, EdgeKind::Syntax, parent.children, id)?;
                        parent.children += 1;
                    }
                    if let Some(target) = target {
                        target.check(summary)?;
                        edges.insert(id, EdgeKind::RefersTo, 0, target)?;
                    }
                    (id, container)
                }
            };
            self.spans.add(id, SourceSpan { start, end }, name)?;
            if container {
                scopes.push(Scope {
                    id,
                    end,
                    children: 0,
                });
            }
        }
        Ok(())
    }
}
