use std::io::{BufReader, Read};

use anyhow::{Context, Result, ensure};
use redb::{ReadableTable, Table, WriteTransaction};

use crate::{
    Attribute, Database, EdgeKind as E, LOCATIONS, LocationKey, NodeId as Id, NodeKind as K,
    SNAPSHOTS, SYMBOLS, SnapshotId, Summary, SymbolKey, USES, UseKey,
    graph::{EDGES, Edges, NAMES, Record},
    model::{BlockInfo, Model, OpInfo, Pos, RegionInfo, ValueDef, ValueInfo},
    pages::{Encoder, Kind},
    source::Lines,
    spans::{Events, PENDING},
    stream,
};

impl Database {
    /// Preserve source even when no dialect engine is available.
    pub fn import_source(&self, source: impl Read) -> Result<SnapshotId> {
        self.import(source, |_| Ok(None))
    }

    pub fn import_model(&self, source: impl Read, model: &Model) -> Result<SnapshotId> {
        self.import_with_spans(source, model, &[])
    }

    /// Append a borrowed model and engine spans, both from the same document.
    pub fn import_with_spans(
        &self,
        source: impl Read,
        model: &Model,
        spans: &[crate::model::Span],
    ) -> Result<SnapshotId> {
        self.import(source, |writer| {
            for op in &model.ops {
                writer.op(op)?;
            }
            for region in &model.regions {
                writer.region(region)?;
            }
            for block in &model.blocks {
                writer.block(block)?;
            }
            for value in &model.values {
                writer.value(value)?;
            }
            for span in spans {
                writer.events.engine(&writer.lines, span)?;
            }
            Ok(Some(model.root))
        })
    }

    /// Stream a bare Model, an engine AnalyzeResult, or a pliron/model result
    /// with UTF-16 opRanges. The caller pairs the source with its analysis.
    pub fn import_json(&self, source: impl Read, model: impl Read) -> Result<SnapshotId> {
        self.import(source, |writer| {
            stream::read(BufReader::new(model), writer).map(Some)
        })
    }

    /// Add a model and optional spans to a previously source-only snapshot.
    /// A published semantic index cannot be overwritten.
    pub fn index_json(&self, id: SnapshotId, model: impl Read) -> Result<()> {
        let tx = self.0.begin_write()?;
        let previous = crate::summary(&tx.open_table(SNAPSHOTS)?, id)?;
        ensure!(previous.ops == 0, "snapshot is already indexed");
        let mut writer = Writer::new(&tx, id.0, previous.lines, previous.bytes)?;
        let root = stream::read(BufReader::new(model), &mut writer)?;
        writer.publish(Some(root))?;
        tx.delete_table(PENDING)?;
        tx.commit()?;
        Ok(())
    }

    fn import(
        &self,
        source: impl Read,
        write: impl FnOnce(&mut Writer<'_>) -> Result<Option<u32>>,
    ) -> Result<SnapshotId> {
        let tx = self.0.begin_write()?;
        let last = tx
            .open_table(SNAPSHOTS)?
            .last()?
            .map_or(0, |(key, _)| key.value());
        let id = last.checked_add(1).context("no snapshot IDs left")?;
        let mut writer = Writer::new(&tx, id, 0, 0)?;
        writer.lines.write(&tx, &mut writer.pages, source)?;
        let root = write(&mut writer)?;
        writer.publish(root)?;
        tx.delete_table(PENDING)?;
        tx.commit()?;
        Ok(SnapshotId(id))
    }
}

// IDs are dense. Tracking the largest reference to each arena is sufficient
// for bounds checking forward references without retaining an edge list.
#[derive(Default)]
struct References {
    op: Option<u32>,
    region: Option<u32>,
    block: Option<u32>,
    value: Option<u32>,
}

pub(crate) struct Writer<'a> {
    id: u64,
    tx: &'a WriteTransaction,
    pages: Encoder<'a>,
    pub lines: Lines<'a>,
    pub events: Events<'a>,
    edges: Edges<'a>,
    names: redb::MultimapTable<'a, (u64, &'static str), u32>,
    symbols: Table<'a, SymbolKey, ()>,
    locations: Table<'a, LocationKey, ()>,
    uses: Table<'a, UseKey, ()>,
    refs: References,
}

impl<'a> Writer<'a> {
    fn new(tx: &'a WriteTransaction, id: u64, count: u32, bytes: u64) -> Result<Self> {
        Ok(Self {
            id,
            tx,
            pages: Encoder::new(tx, id)?,
            lines: Lines::open(tx, id, count, bytes)?,
            events: Events::new(tx, id)?,
            edges: Edges {
                snapshot: id,
                table: tx.open_table(EDGES)?,
            },
            names: tx.open_multimap_table(NAMES)?,
            symbols: tx.open_table(SYMBOLS)?,
            locations: tx.open_table(LOCATIONS)?,
            uses: tx.open_table(USES)?,
            refs: References::default(),
        })
    }

    fn check_pos(&self, pos: Pos) -> Result<()> {
        ensure!(
            (1..=self.lines.count).contains(&pos.line) && pos.column > 0,
            "invalid source position {}:{}",
            pos.line,
            pos.column
        );
        Ok(())
    }

    pub fn op(&mut self, op: &OpInfo) -> Result<()> {
        let record = Record {
            parent: op.parent_block.map(Id::Block),
            kind: K::Operation {
                name: op.opid.clone(),
                symbol: op.symbol.clone(),
                traits: op.traits,
                location: op.pos.map(|p| (p.line, p.column)),
                attributes: op
                    .attrs
                    .iter()
                    .map(|a| Attribute {
                        key: a.key.clone(),
                        text: a.text.clone(),
                        truncated: a.truncated,
                    })
                    .collect(),
                notes: op.notes.clone(),
            },
        };
        let id = self.pages.push(Kind::Op, &record)?;
        self.names.insert((self.id, op.opid.as_str()), id)?;
        let node = Id::Operation(id);
        self.edges.list(node, E::Region, &op.regions, Id::Region)?;
        self.edges.list(node, E::Result, &op.results, Id::Value)?;
        self.edges.list(node, E::Operand, &op.operands, Id::Value)?;
        self.edges
            .list(node, E::Successor, &op.successors, Id::Block)?;
        if let Some(name) = &op.symbol {
            self.symbols.insert((self.id, name.as_str(), id), ())?;
        }
        if let Some(pos) = op.pos {
            self.check_pos(pos)?;
            self.locations
                .insert((self.id, pos.line, pos.column, id), ())?;
        }
        for (i, &value) in op.operands.iter().enumerate() {
            self.uses
                .insert((self.id, value, id, u32::try_from(i)?), ())?;
        }
        self.refs.block = self
            .refs
            .block
            .max(op.parent_block)
            .max(op.successors.iter().copied().max());
        self.refs.region = self.refs.region.max(op.regions.iter().copied().max());
        self.refs.value = self
            .refs
            .value
            .max(op.operands.iter().chain(&op.results).copied().max());
        Ok(())
    }

    pub fn region(&mut self, region: &RegionInfo) -> Result<()> {
        let id = self.pages.push(
            Kind::Region,
            &Record {
                parent: Some(Id::Operation(region.parent_op)),
                kind: K::Region,
            },
        )?;
        self.edges
            .list(Id::Region(id), E::Block, &region.blocks, Id::Block)?;
        self.refs.op = self.refs.op.max(Some(region.parent_op));
        self.refs.block = self.refs.block.max(region.blocks.iter().copied().max());
        Ok(())
    }

    pub fn block(&mut self, block: &BlockInfo) -> Result<()> {
        if let Some(pos) = block.pos {
            self.check_pos(pos)?;
        }
        let id = self.pages.push(
            Kind::Block,
            &Record {
                parent: Some(Id::Region(block.region)),
                kind: K::Block {
                    label: block.label.clone(),
                    location: block.pos.map(|p| (p.line, p.column)),
                },
            },
        )?;
        self.edges
            .list(Id::Block(id), E::Operation, &block.ops, Id::Operation)?;
        self.edges
            .list(Id::Block(id), E::Argument, &block.args, Id::Value)?;
        self.refs.region = self.refs.region.max(Some(block.region));
        self.refs.op = self.refs.op.max(block.ops.iter().copied().max());
        self.refs.value = self.refs.value.max(block.args.iter().copied().max());
        Ok(())
    }

    pub fn value(&mut self, value: &ValueInfo) -> Result<()> {
        let ty = value.ty.clone();
        let name = value.given_name.clone();
        let (parent, kind) = match value.def {
            ValueDef::Result { op, index } => {
                self.refs.op = self.refs.op.max(Some(op));
                (Some(Id::Operation(op)), K::Result { index, ty, name })
            }
            ValueDef::Arg { block, index } => {
                self.refs.block = self.refs.block.max(Some(block));
                (Some(Id::Block(block)), K::BlockArgument { index, ty, name })
            }
            ValueDef::Detached { unresolved } => (
                None,
                K::Detached {
                    unresolved,
                    ty,
                    name,
                },
            ),
        };
        self.pages.push(Kind::Value, &Record { parent, kind })?;
        Ok(())
    }

    fn publish(mut self, root: Option<u32>) -> Result<()> {
        for (kind, reference) in [
            (Kind::Op, self.refs.op.max(root)),
            (Kind::Region, self.refs.region),
            (Kind::Block, self.refs.block),
            (Kind::Value, self.refs.value),
        ] {
            if let Some(id) = reference {
                ensure!(
                    id < self.pages.count(kind),
                    "dangling {kind:?} reference {id}"
                );
            }
        }
        let mut summary = Summary {
            root: root.unwrap_or_default(),
            bytes: self.lines.bytes,
            syntax: 0,
            ops: self.pages.count(Kind::Op),
            regions: self.pages.count(Kind::Region),
            blocks: self.pages.count(Kind::Block),
            values: self.pages.count(Kind::Value),
            lines: self.lines.count,
        };
        self.events
            .finish(&summary, &mut self.pages, &mut self.edges)?;
        summary.syntax = self.pages.count(Kind::Syntax);
        self.pages.finish()?;
        self.tx
            .open_table(SNAPSHOTS)?
            .insert(self.id, serde_json::to_vec(&summary)?.as_slice())?;
        Ok(())
    }
}
