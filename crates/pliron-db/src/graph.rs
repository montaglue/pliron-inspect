//! Snapshot-local graph handles and lazy adjacency lists.
use anyhow::{Context, Result, bail, ensure};
use redb::{
    MultimapTableDefinition, ReadOnlyMultimapTable, ReadOnlyTable, ReadableMultimapTable,
    ReadableTable, Table, TableDefinition,
};
use serde::{Deserialize, Serialize};

use crate::{Snapshot, SourceSpan, Summary, pages::Kind};

/// Arena IDs match the input model. Syntax IDs are assigned in source order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeId {
    Operation(u32),
    Region(u32),
    Block(u32),
    Value(u32),
    Syntax(u32),
}

impl NodeId {
    pub(crate) fn parts(self) -> (Kind, u32) {
        match self {
            Self::Operation(i) => (Kind::Op, i),
            Self::Region(i) => (Kind::Region, i),
            Self::Block(i) => (Kind::Block, i),
            Self::Value(i) => (Kind::Value, i),
            Self::Syntax(i) => (Kind::Syntax, i),
        }
    }

    pub(crate) fn key(self) -> u64 {
        let (arena, id) = self.parts();
        ((arena as u64) << 32) | u64::from(id)
    }

    pub(crate) fn decode(key: u64) -> Result<Self> {
        let id = key as u32;
        Ok(match key >> 32 {
            0 => Self::Operation(id),
            1 => Self::Region(id),
            2 => Self::Block(id),
            3 => Self::Value(id),
            5 => Self::Syntax(id),
            _ => bail!("invalid node key {key}"),
        })
    }

    pub(crate) fn check(self, summary: &Summary) -> Result<()> {
        let count = match self {
            Self::Operation(_) => summary.ops,
            Self::Region(_) => summary.regions,
            Self::Block(_) => summary.blocks,
            Self::Value(_) => summary.values,
            Self::Syntax(_) => summary.syntax,
        };
        ensure!(self.parts().1 < count, "unknown node {self:?}");
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribute {
    pub key: String,
    pub text: String,
    pub truncated: bool,
}

/// The small, local part of a node. All lists of related nodes live in the
/// edge index. A location hint is a one-based (line, scalar column) pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind {
    Operation {
        name: String,
        symbol: Option<String>,
        traits: u32,
        location: Option<(u32, u32)>,
        attributes: Vec<Attribute>,
        notes: Vec<String>,
    },
    Region,
    Block {
        label: Option<String>,
        location: Option<(u32, u32)>,
    },
    Result {
        index: u32,
        ty: String,
        name: Option<String>,
    },
    BlockArgument {
        index: u32,
        ty: String,
        name: Option<String>,
    },
    Detached {
        unresolved: bool,
        ty: String,
        name: Option<String>,
    },
    Operand,
    Successor,
    BlockLabel,
    Type {
        text: String,
    },
    Attribute,
    AttributeKey,
    Keyword,
    Token {
        token_type: String,
    },
    ParseError,
    /// The parser reports braces without a semantic region ID.
    RegionSyntax {
        closed: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    pub parent: Option<NodeId>,
    pub kind: NodeKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    pub kind: NodeKind,
    pub parent: Option<NodeId>,
    pub span: Option<SourceSpan>,
    pub name_span: Option<SourceSpan>,
}

/// Each relation preserves the producer's order and repeated destinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EdgeKind {
    Region,
    Block,
    Operation,
    Result,
    Argument,
    Syntax,
    Operand,
    Successor,
    /// A source occurrence referring to a value or block.
    RefersTo,
}

type EdgeKey = (u64, u64, u8, u32);
pub(crate) const EDGES: TableDefinition<EdgeKey, u64> = TableDefinition::new("edges");
pub(crate) const NAMES: MultimapTableDefinition<(u64, &str), u32> =
    MultimapTableDefinition::new("op_names");

pub(crate) struct Edges<'a> {
    pub snapshot: u64,
    pub table: Table<'a, EdgeKey, u64>,
}

impl Edges<'_> {
    pub fn insert(&mut self, owner: NodeId, kind: EdgeKind, slot: u32, dest: NodeId) -> Result<()> {
        self.table
            .insert((self.snapshot, owner.key(), kind as u8, slot), dest.key())?;
        Ok(())
    }
    pub fn list(
        &mut self,
        owner: NodeId,
        kind: EdgeKind,
        ids: &[u32],
        target: fn(u32) -> NodeId,
    ) -> Result<()> {
        for (slot, &id) in ids.iter().enumerate() {
            self.insert(owner, kind, slot.try_into()?, target(id))?;
        }
        Ok(())
    }
}

pub(crate) struct Graph {
    pub edges: ReadOnlyTable<EdgeKey, u64>,
    pub names: ReadOnlyMultimapTable<(u64, &'static str), u32>,
}

/// Opaque continuation returned by a page of child edges.
#[derive(Debug, Clone, Copy)]
pub struct ChildCursor(u8, u32);

impl Snapshot {
    pub(crate) fn record(&self, id: NodeId) -> Result<Record> {
        id.check(&self.summary)?;
        let (arena, index) = id.parts();
        self.records.get(arena, index)
    }

    pub fn node(&self, id: NodeId) -> Result<Node> {
        // Syntax nodes are produced in source order, with their spans inline.
        if let NodeId::Syntax(index) = id {
            id.check(&self.summary)?;
            return self.records.get(Kind::Syntax, index);
        }
        let record = self.record(id)?;
        let (span, name_span) = self.source.spans(id)?;
        Ok(Node {
            id,
            parent: record.parent,
            kind: record.kind,
            span,
            name_span,
        })
    }

    fn adjacent(
        &self,
        id: NodeId,
        from: EdgeKind,
        to: EdgeKind,
    ) -> Result<impl Iterator<Item = Result<NodeId>> + '_> {
        id.check(&self.summary)?;
        let key = |kind: EdgeKind, i| (self.id.0, id.key(), kind as u8, i);
        Ok(self
            .graph
            .edges
            .range(key(from, 0)..=key(to, u32::MAX))?
            .map(|row| NodeId::decode(row?.1.value())))
    }

    /// Contained IR and syntax, grouped by relation and ordered within each group.
    pub fn children(&self, id: NodeId) -> Result<impl Iterator<Item = Result<NodeId>> + '_> {
        self.adjacent(id, EdgeKind::Region, EdgeKind::Syntax)
    }

    /// Read at most `limit` child IDs. Pass the returned cursor to the
    /// next call with this snapshot and parent to resume in index order.
    pub fn children_page(
        &self,
        id: NodeId,
        cursor: Option<ChildCursor>,
        limit: usize,
    ) -> Result<(Vec<NodeId>, Option<ChildCursor>)> {
        anyhow::ensure!(limit > 0, "child page size must be positive");
        id.check(&self.summary)?;
        let ChildCursor(kind, slot) = cursor.unwrap_or(ChildCursor(EdgeKind::Region as u8, 0));
        let key = |k, i| (self.id.0, id.key(), k, i);
        let mut children = Vec::new();
        for row in self
            .graph
            .edges
            .range(key(kind, slot)..=key(EdgeKind::Syntax as u8, u32::MAX))?
        {
            let (key, dest) = row?;
            if children.len() == limit {
                let (_, _, kind, slot) = key.value();
                return Ok((children, Some(ChildCursor(kind, slot))));
            }
            children.push(NodeId::decode(dest.value())?);
        }
        Ok((children, None))
    }

    pub fn edges(
        &self,
        id: NodeId,
        kind: EdgeKind,
    ) -> Result<impl Iterator<Item = Result<NodeId>> + '_> {
        self.adjacent(id, kind, kind)
    }

    /// Look up a single slot without collecting the list.
    pub fn edge(&self, id: NodeId, kind: EdgeKind, slot: u32) -> Result<NodeId> {
        id.check(&self.summary)?;
        let dest = self
            .graph
            .edges
            .get((self.id.0, id.key(), kind as u8, slot))?
            .with_context(|| format!("missing {kind:?} slot {slot} on {id:?}"))?;
        NodeId::decode(dest.value())
    }

    pub fn operations_named(&self, name: &str) -> Result<impl Iterator<Item = Result<u32>> + '_> {
        Ok(self
            .graph
            .names
            .get((self.id.0, name))?
            .map(|row| Ok(row?.value())))
    }
}
