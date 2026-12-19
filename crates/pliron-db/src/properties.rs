//! Mutable annotations live outside the structural index. Each reader
//! observes the annotations committed before its read transaction began.
use crate::{Database, NodeId, SNAPSHOTS, Snapshot, SnapshotId, Summary};
use anyhow::{Result, ensure};
use redb::{ReadOnlyTable, ReadTransaction, ReadableTable, TableDefinition, WriteTransaction};
pub use serde_json::Value as PropertyValue;

type PropertyKey = (u64, u64, &'static str);
type LookupKey = (u64, &'static str, u64);
type LinkKey = (u64, u64, &'static str, u64);
const PROPERTIES: TableDefinition<PropertyKey, &[u8]> = TableDefinition::new("properties");
const LOOKUP: TableDefinition<LookupKey, ()> = TableDefinition::new("property_names");
const LINKS: TableDefinition<LinkKey, ()> = TableDefinition::new("links");

pub(crate) struct Properties {
    values: ReadOnlyTable<PropertyKey, &'static [u8]>,
    lookup: ReadOnlyTable<LookupKey, ()>,
    links: ReadOnlyTable<LinkKey, ()>,
}
impl Properties {
    pub fn open(tx: &ReadTransaction) -> Result<Self> {
        Ok(Self {
            values: tx.open_table(PROPERTIES)?,
            lookup: tx.open_table(LOOKUP)?,
            links: tx.open_table(LINKS)?,
        })
    }
    pub fn create(tx: &WriteTransaction) -> Result<()> {
        tx.open_table(PROPERTIES)?;
        tx.open_table(LOOKUP)?;
        tx.open_table(LINKS)?;
        Ok(())
    }
}

pub struct Annotations<'a> {
    snapshot: u64,
    summary: Summary,
    values: redb::Table<'a, PropertyKey, &'static [u8]>,
    lookup: redb::Table<'a, LookupKey, ()>,
    links: redb::Table<'a, LinkKey, ()>,
}

impl Annotations<'_> {
    /// Store any JSON property. Use a qualified key such as `analysis.loop_depth`.
    pub fn set(&mut self, id: NodeId, name: &str, value: PropertyValue) -> Result<()> {
        id.check(&self.summary)?;
        ensure!(!name.is_empty(), "empty property name");
        self.values.insert(
            (self.snapshot, id.key(), name),
            serde_json::to_vec(&value)?.as_slice(),
        )?;
        self.lookup.insert((self.snapshot, name, id.key()), ())?;
        Ok(())
    }
    pub fn remove(&mut self, id: NodeId, name: &str) -> Result<()> {
        id.check(&self.summary)?;
        self.values.remove((self.snapshot, id.key(), name))?;
        self.lookup.remove((self.snapshot, name, id.key()))?;
        Ok(())
    }
    /// Add a named, snapshot-local relationship, e.g. `analysis.dominates`.
    pub fn link(&mut self, from: NodeId, name: &str, to: NodeId) -> Result<()> {
        from.check(&self.summary)?;
        to.check(&self.summary)?;
        ensure!(!name.is_empty(), "empty relation name");
        self.links
            .insert((self.snapshot, from.key(), name, to.key()), ())?;
        Ok(())
    }
    pub fn unlink(&mut self, from: NodeId, name: &str, to: NodeId) -> Result<()> {
        from.check(&self.summary)?;
        to.check(&self.summary)?;
        self.links
            .remove((self.snapshot, from.key(), name, to.key()))?;
        Ok(())
    }
}

impl Database {
    /// Publish an analysis in one transaction. Existing snapshots keep their
    /// consistent read view until reopened with `snapshot`.
    pub fn annotate(
        &self,
        id: SnapshotId,
        write: impl FnOnce(&mut Annotations<'_>) -> Result<()>,
    ) -> Result<()> {
        let tx = self.0.begin_write()?;
        let summary = super::summary(&tx.open_table(SNAPSHOTS)?, id)?;
        write(&mut Annotations {
            snapshot: id.0,
            summary,
            values: tx.open_table(PROPERTIES)?,
            lookup: tx.open_table(LOOKUP)?,
            links: tx.open_table(LINKS)?,
        })?;
        tx.commit()?;
        Ok(())
    }
}

impl Snapshot {
    pub fn property(&self, id: NodeId, name: &str) -> Result<Option<PropertyValue>> {
        id.check(&self.summary)?;
        let row = self.properties.values.get((self.id.0, id.key(), name))?;
        Ok(row.map(|v| serde_json::from_slice(v.value())).transpose()?)
    }
    /// List this node's annotations in key order.
    pub fn properties(
        &self,
        id: NodeId,
    ) -> Result<impl Iterator<Item = Result<(String, PropertyValue)>> + '_> {
        id.check(&self.summary)?;
        let start = (self.id.0, id.key(), "");
        let next = (self.id.0, id.key() + 1, "");
        Ok(self.properties.values.range(start..next)?.map(|r| {
            let (key, value) = r?;
            Ok((
                key.value().2.to_owned(),
                serde_json::from_slice(value.value())?,
            ))
        }))
    }

    pub fn nodes_with_property(
        &self,
        name: &str,
    ) -> Result<impl Iterator<Item = Result<NodeId>> + '_> {
        let key = |id| (self.id.0, name, id);
        Ok(self
            .properties
            .lookup
            .range(key(0)..=key(u64::MAX))?
            .map(|r| NodeId::decode(r?.0.value().2)))
    }
    pub fn links(
        &self,
        from: NodeId,
        name: &str,
    ) -> Result<impl Iterator<Item = Result<NodeId>> + '_> {
        from.check(&self.summary)?;
        let key = |id| (self.id.0, from.key(), name, id);
        Ok(self
            .properties
            .links
            .range(key(0)..=key(u64::MAX))?
            .map(|r| NodeId::decode(r?.0.value().3)))
    }
}
