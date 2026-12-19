//! Byte-addressable UTF-8 source and its interval index.
use crate::{
    NodeId, Snapshot,
    pages::{Encoder, Kind},
};
use anyhow::{Context, Result, ensure};
use redb::{
    ReadOnlyTable, ReadTransaction, ReadableTable, Table, TableDefinition, WriteTransaction,
};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};

/// Half-open byte offsets in the original UTF-8 source, including any CRLFs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpan {
    pub start: u64,
    pub end: u64,
}

impl SourceSpan {
    pub fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

type LineInfo = (u64, u32, &'static [u8]);
const LINES: TableDefinition<(u64, u32), LineInfo> = TableDefinition::new("lines");
const OFFSETS: TableDefinition<(u64, u64), u32> = TableDefinition::new("offsets");
type Bounds = (u64, u64, Option<(u64, u64)>);
pub(crate) const SPANS: TableDefinition<(u64, u64), Bounds> = TableDefinition::new("spans");
type IntervalKey = (u64, u8, u64, u64); // snapshot, length class, start, node
pub(crate) const INTERVALS: TableDefinition<IntervalKey, u64> = TableDefinition::new("intervals");

// Allow the final length class to cover the full u64 range.
fn band(len: u64) -> u8 {
    (64 - len.saturating_sub(1).leading_zeros() as u8)
        .max(4)
        .next_multiple_of(4)
}

pub(crate) struct Lines<'a> {
    snapshot: u64,
    table: Table<'a, (u64, u32), LineInfo>,
    pub count: u32,
    pub bytes: u64,
}

impl<'a> Lines<'a> {
    pub fn open(tx: &'a WriteTransaction, snapshot: u64, count: u32, bytes: u64) -> Result<Self> {
        Ok(Self {
            snapshot,
            table: tx.open_table(LINES)?,
            count,
            bytes,
        })
    }

    pub fn write(
        &mut self,
        tx: &WriteTransaction,
        pages: &mut Encoder,
        input: impl Read,
    ) -> Result<()> {
        let mut offsets = tx.open_table(OFFSETS)?;
        let mut source = BufReader::new(input);
        let mut line = String::new();
        let mut trailing_lf = true;
        while source.read_line(&mut line)? != 0 {
            pages.push(Kind::Line, &line)?;
            self.count += 1;
            let text = line
                .strip_suffix("\r\n")
                .or_else(|| line.strip_suffix('\n'))
                .unwrap_or(&line);
            // ASCII is the common case. For other lines retain scalar widths,
            // enough to convert both engine and LSP positions without rereading.
            let widths = if text.is_ascii() {
                Vec::new()
            } else {
                text.chars().map(|c| c.len_utf8() as u8).collect()
            };
            self.table.insert(
                (self.snapshot, self.count),
                (self.bytes, u32::try_from(text.len())?, widths.as_slice()),
            )?;
            offsets.insert((self.snapshot, self.bytes), self.count)?;
            self.bytes += line.len() as u64;
            trailing_lf = line.ends_with('\n');
            line.clear();
        }
        // An end position on the empty line after a final LF is valid.
        if trailing_lf && self.count < u32::MAX {
            self.table
                .insert((self.snapshot, self.count + 1), (self.bytes, 0, &[][..]))?;
        }
        Ok(())
    }

    /// One-based line, zero-based column. LSP columns count UTF-16 code units.
    pub fn offset(&self, line: u32, column: u32, utf16: bool) -> Result<u64> {
        let entry = self
            .table
            .get((self.snapshot, line))?
            .with_context(|| format!("unknown source line {line}"))?;
        let (base, len, widths) = entry.value();
        ensure!(column <= len, "column {column} outside line {line}");
        if widths.is_empty() {
            return Ok(base + u64::from(column));
        }
        let mut units = 0;
        let mut bytes = 0;
        for &w in widths {
            if units >= column {
                break;
            }
            units += if utf16 && w == 4 { 2 } else { 1 };
            bytes += u64::from(w);
        }
        ensure!(units == column, "invalid column {column} on line {line}");
        Ok(base + bytes)
    }
}

pub(crate) struct SpanWriter<'a> {
    snapshot: u64,
    spans: Table<'a, (u64, u64), Bounds>,
    intervals: Table<'a, IntervalKey, u64>,
}

impl<'a> SpanWriter<'a> {
    pub fn new(tx: &'a WriteTransaction, snapshot: u64) -> Result<Self> {
        Ok(Self {
            snapshot,
            spans: tx.open_table(SPANS)?,
            intervals: tx.open_table(INTERVALS)?,
        })
    }

    pub fn add(&mut self, id: NodeId, span: SourceSpan, name: Option<SourceSpan>) -> Result<()> {
        let SourceSpan { start, end } = span;
        // Semantic records may have been written before their spans. Syntax
        // records already carry both ranges in their compressed page.
        if !matches!(id, NodeId::Syntax(_)) {
            let bounds = (start, end, name.map(|n| (n.start, n.end)));
            ensure!(
                self.spans
                    .insert((self.snapshot, id.key()), bounds)?
                    .is_none(),
                "duplicate span for {id:?}"
            );
        }
        if start != end {
            self.intervals
                .insert((self.snapshot, band(end - start), start, id.key()), end)?;
        }
        Ok(())
    }
}

pub(crate) struct SourceIndex {
    snapshot: u64,
    offsets: ReadOnlyTable<(u64, u64), u32>,
    spans: ReadOnlyTable<(u64, u64), Bounds>,
    intervals: ReadOnlyTable<IntervalKey, u64>,
}

impl SourceIndex {
    pub fn open(tx: &ReadTransaction, snapshot: u64) -> Result<Self> {
        Ok(Self {
            snapshot,
            offsets: tx.open_table(OFFSETS)?,
            spans: tx.open_table(SPANS)?,
            intervals: tx.open_table(INTERVALS)?,
        })
    }
    pub fn spans(&self, id: NodeId) -> Result<(Option<SourceSpan>, Option<SourceSpan>)> {
        let Some(row) = self.spans.get((self.snapshot, id.key()))? else {
            return Ok((None, None));
        };
        let (start, end, name) = row.value();
        Ok((
            Some(SourceSpan { start, end }),
            name.map(|(start, end)| SourceSpan { start, end }),
        ))
    }
}

impl Snapshot {
    /// Collect just the requested range. For large ranges use [`Self::write_text`].
    pub fn text(&self, span: SourceSpan) -> Result<String> {
        let mut bytes = Vec::new();
        self.write_text(span, &mut bytes)?;
        Ok(String::from_utf8(bytes)?)
    }

    /// Stream original source bytes to a writer, decoding only intersecting pages.
    pub fn write_text(&self, span: SourceSpan, mut out: impl Write) -> Result<()> {
        ensure!(
            span.start <= span.end && span.end <= self.summary.bytes,
            "span outside source"
        );
        if span.start == self.summary.bytes {
            return Ok(());
        }
        let key = |byte| (self.id.0, byte);
        let (first, line) = self
            .source
            .offsets
            .range(key(0)..=key(span.start))?
            .next_back()
            .transpose()?
            .context("missing source line")?;
        let mut base = first.value().1;
        for number in line.value()..=self.summary.lines {
            let text = self.line(number)?;
            let start = span.start.saturating_sub(base) as usize;
            let end = (span.end - base).min(text.len() as u64) as usize;
            let part = text
                .get(start..end)
                .context("span splits a UTF-8 character")?;
            out.write_all(part.as_bytes())?;
            base += text.len() as u64;
            if base >= span.end {
                return Ok(());
            }
        }
        anyhow::bail!("incomplete source")
    }

    pub fn node_span(&self, id: NodeId) -> Result<Option<SourceSpan>> {
        if matches!(id, NodeId::Syntax(_)) {
            return Ok(self.node(id)?.span);
        }
        id.check(&self.summary)?;
        Ok(self.source.spans(id)?.0)
    }

    pub fn operation_span(&self, op: u32) -> Result<Option<SourceSpan>> {
        self.node_span(NodeId::Operation(op))
    }

    pub fn node_text(&self, id: NodeId) -> Result<Option<String>> {
        self.node_span(id)?.map(|s| self.text(s)).transpose()
    }

    pub fn operation_text(&self, op: u32) -> Result<Option<String>> {
        self.node_text(NodeId::Operation(op))
    }

    /// All indexed spans covering this byte, shortest first. Each length
    /// class needs only a bounded search backwards from the requested offset.
    pub fn nodes_at_offset(&self, offset: u64) -> Result<Vec<NodeId>> {
        ensure!(offset <= self.summary.bytes, "offset outside source");
        let mut hits = Vec::new();
        for b in (4..=band(self.summary.bytes)).step_by(4) {
            let max = 1u64.checked_shl(b as u32).unwrap_or(u64::MAX);
            let lo = (self.id.0, b, offset.saturating_sub(max - 1), 0);
            let hi = (self.id.0, b, offset, u64::MAX);
            for row in self.source.intervals.range(lo..=hi)? {
                let (key, end) = row?;
                let (_, _, start, id) = key.value();
                if offset < end.value() {
                    hits.push((end.value() - start, id));
                }
            }
        }
        hits.sort_unstable();
        hits.into_iter().map(|(_, id)| NodeId::decode(id)).collect()
    }
}
