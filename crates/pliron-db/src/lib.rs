//! Persistent textual IR with a graph, byte ranges and independent annotations.
//!
//! [`Database::import_json`] ingests one record at a time. [`Snapshot`] reads
//! individual records, preserving the model's snapshot-local, zero-based IDs.
//! Source lines and columns are one-based. See `docs/pliron-db.md` in the repository.

pub mod artifact;
mod graph;
mod import;
pub mod model;
mod pages;
mod properties;
mod source;
mod spans;
mod stream;

use std::path::Path;

use anyhow::{Context, Result, ensure};
use redb::{ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

pub use graph::{Attribute, ChildCursor, EdgeKind, Node, NodeId, NodeKind};
use pages::{Decoder, Kind};
pub use properties::{Annotations, PropertyValue};
pub use source::SourceSpan;

const VERSION: u32 = 2;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const FORMAT: TableDefinition<&str, u32> = TableDefinition::new("format");
const SNAPSHOTS: TableDefinition<u64, &[u8]> = TableDefinition::new("snapshots");

type SymbolKey = (u64, &'static str, u32);
type LocationKey = (u64, u32, u32, u32); // snapshot, line, column, op
type UseKey = (u64, u32, u32, u32); // snapshot, value, user, operand
const SYMBOLS: TableDefinition<SymbolKey, ()> = TableDefinition::new("symbols");
const LOCATIONS: TableDefinition<LocationKey, ()> = TableDefinition::new("locations");
const USES: TableDefinition<UseKey, ()> = TableDefinition::new("uses");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SnapshotId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub root: u32,
    pub ops: u32,
    pub regions: u32,
    pub blocks: u32,
    pub values: u32,
    pub lines: u32,
    pub bytes: u64,
    pub syntax: u32,
}

impl Summary {
    /// A source-only snapshot has no semantic root.
    pub fn root_node(&self) -> Option<NodeId> {
        (self.ops != 0).then_some(NodeId::Operation(self.root))
    }
}

fn summary(table: &impl ReadableTable<u64, &'static [u8]>, id: SnapshotId) -> Result<Summary> {
    let bytes = table
        .get(id.0)?
        .with_context(|| format!("unknown snapshot {}", id.0))?;
    Ok(serde_json::from_slice(bytes.value())?)
}

/// An operand slot. The same operation can use a value more than once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Use {
    pub user: u32,
    pub operand: u32,
}

/// A local file containing immutable sources, indexes and mutable annotations.
pub struct Database(redb::Database);

fn builder() -> redb::Builder {
    let mut builder = redb::Database::builder();
    builder.set_cache_size(CACHE_BYTES);
    builder
}

fn check_format(tx: &ReadTransaction) -> Result<()> {
    let table = tx.open_table(FORMAT)?;
    let version = table
        .get("pliron-db")?
        .context("missing pliron-db version")?
        .value();
    ensure!(
        version == VERSION,
        "unsupported pliron-db version {version}, expected {VERSION}. Reimport inputs into a new database"
    );
    Ok(())
}

impl Database {
    /// Open an existing database or initialize an empty file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db = builder().create(path)?;
        let read = db.begin_read()?;
        if read.list_tables()?.next().is_none() {
            drop(read);
            let tx = db.begin_write()?;
            tx.open_table(FORMAT)?.insert("pliron-db", VERSION)?;
            tx.open_table(SNAPSHOTS)?;
            properties::Properties::create(&tx)?;
            tx.commit()?;
        } else {
            check_format(&read)?;
        }
        Ok(Self(db))
    }

    /// Reclaim free space after a batch of imports. Close readers first.
    pub fn compact(&mut self) -> Result<()> {
        self.0.compact(redb::CompactionMode::Maximum)?;
        Ok(())
    }

    pub fn snapshot(&self, id: SnapshotId) -> Result<Snapshot> {
        Snapshot::load(&self.0.begin_read()?, id)
    }

    /// Visit IDs and counts in insertion order without decoding any IR.
    pub fn snapshots(&self) -> Result<impl Iterator<Item = Result<(SnapshotId, Summary)>>> {
        Self::list(&self.0.begin_read()?)
    }

    /// Enumerate an external archive without acquiring a writer.
    pub fn list_snapshots(path: impl AsRef<Path>) -> Result<Vec<(SnapshotId, Summary)>> {
        let db = builder().open_read_only(path)?;
        let tx = db.begin_read()?;
        check_format(&tx)?;
        Self::list(&tx)?.collect()
    }

    fn list(
        tx: &ReadTransaction,
    ) -> Result<impl Iterator<Item = Result<(SnapshotId, Summary)>> + use<>> {
        let table = tx.open_table(SNAPSHOTS)?;
        Ok(table.range_owned(..)?.map(|row| {
            let (key, value) = row?;
            Ok((
                SnapshotId(key.value()),
                serde_json::from_slice(value.value())?,
            ))
        }))
    }
}

/// A consistent read view. Every lookup is scoped to this snapshot.
pub struct Snapshot {
    id: SnapshotId,
    summary: Summary,
    records: Decoder,
    graph: graph::Graph,
    source: source::SourceIndex,
    properties: properties::Properties,
    symbols: ReadOnlyTable<SymbolKey, ()>,
    locations: ReadOnlyTable<LocationKey, ()>,
    uses: ReadOnlyTable<UseKey, ()>,
}

impl Snapshot {
    /// Open an existing snapshot from disk without acquiring a writer or
    /// creating a missing file. Use [`Database::snapshot`] on an open writer.
    pub fn open(path: impl AsRef<Path>, id: SnapshotId) -> Result<Self> {
        let db = builder().open_read_only(path)?;
        let tx = db.begin_read()?;
        check_format(&tx)?;
        Self::load(&tx, id)
    }

    fn load(tx: &ReadTransaction, id: SnapshotId) -> Result<Self> {
        Ok(Self {
            id,
            summary: summary(&tx.open_table(SNAPSHOTS)?, id)?,
            graph: graph::Graph {
                edges: tx.open_table(graph::EDGES)?,
                names: tx.open_multimap_table(graph::NAMES)?,
            },
            source: source::SourceIndex::open(tx, id.0)?,
            properties: properties::Properties::open(tx)?,
            records: Decoder::new(tx, id.0)?,
            symbols: tx.open_table(SYMBOLS)?,
            locations: tx.open_table(LOCATIONS)?,
            uses: tx.open_table(USES)?,
        })
    }

    pub fn id(&self) -> SnapshotId {
        self.id
    }

    pub fn summary(&self) -> &Summary {
        &self.summary
    }

    /// Original UTF-8 source, including its line ending if present.
    pub fn line(&self, line: u32) -> Result<String> {
        ensure!(
            (1..=self.summary.lines).contains(&line),
            "unknown line {line}"
        );
        self.records.get(Kind::Line, line - 1)
    }

    /// All exact symbol matches, including names repeated in different scopes.
    pub fn lookup_symbol(&self, name: &str) -> Result<impl Iterator<Item = Result<u32>> + '_> {
        let key = |op| (self.id.0, name, op);
        Ok(self
            .symbols
            .range(key(0)..=key(u32::MAX))?
            .map(|row| Ok(row?.0.value().2)))
    }

    /// Operations starting on this source line, in column and then ID order.
    pub fn ops_on_line(&self, line: u32) -> Result<impl Iterator<Item = Result<u32>> + '_> {
        ensure!(
            (1..=self.summary.lines).contains(&line),
            "unknown line {line}"
        );
        let key = |n| (self.id.0, line, n, n);
        Ok(self
            .locations
            .range(key(0)..=key(u32::MAX))?
            .map(|row| Ok(row?.0.value().3)))
    }

    pub fn uses(&self, value: u32) -> Result<impl Iterator<Item = Result<Use>> + '_> {
        ensure!(value < self.summary.values, "unknown value {value}");
        let key = |n| (self.id.0, value, n, n);
        Ok(self.uses.range(key(0)..=key(u32::MAX))?.map(|row| {
            let (_, _, user, operand) = row?.0.value();
            Ok(Use { user, operand })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_newer_formats_on_both_open_paths() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        {
            let db = Database::open(file.path())?;
            let tx = db.0.begin_write()?;
            tx.open_table(FORMAT)?.insert("pliron-db", VERSION + 1)?;
            tx.commit()?;
        }
        let err = Database::open(file.path()).err().unwrap();
        assert!(err.to_string().contains("unsupported pliron-db version"));
        let err = Snapshot::open(file.path(), SnapshotId(1)).err().unwrap();
        assert!(err.to_string().contains("unsupported pliron-db version"));
        Ok(())
    }
}
