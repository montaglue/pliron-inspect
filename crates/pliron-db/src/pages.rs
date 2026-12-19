//! Each arena has its own sequence of pages. A page starts at an explicit
//! record ID, so a large record need not inflate all the other pages.
use std::{io::Read, sync::Mutex};

use anyhow::{Context, Result, ensure};
use redb::{
    ReadOnlyTable, ReadTransaction, ReadableTable, Table, TableDefinition, WriteTransaction,
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub(crate) enum Kind {
    Op = 0,
    Region = 1,
    Block = 2,
    Value = 3,
    Line = 4,
    Syntax = 5,
}
use Kind::*;

const KINDS: [Kind; 6] = [Op, Region, Block, Value, Line, Syntax];
const PAGE_BYTES: usize = 64 * 1024;
const PAGE_ROWS: u32 = 256;
// Reject unreasonably large records and cap decompression even on a damaged file.
const MAX_BYTES: usize = 64 * 1024 * 1024;

type Key = (u64, u8, u32); // snapshot, kind, first record
type Hash = [u8; 32];
const DIRECTORY: TableDefinition<Key, Hash> = TableDefinition::new("pages");
const BLOBS: TableDefinition<Hash, &[u8]> = TableDefinition::new("blobs");

#[derive(Default)]
struct Buffer {
    first: u32,
    next: u32,
    data: Vec<u8>,
}

pub(crate) struct Encoder<'a> {
    snapshot: u64,
    directory: Table<'a, Key, Hash>,
    blobs: Table<'a, Hash, &'static [u8]>,
    buffers: [Buffer; KINDS.len()],
}

impl<'a> Encoder<'a> {
    pub fn new(tx: &'a WriteTransaction, snapshot: u64) -> Result<Self> {
        Ok(Self {
            snapshot,
            directory: tx.open_table(DIRECTORY)?,
            blobs: tx.open_table(BLOBS)?,
            buffers: Default::default(),
        })
    }

    pub fn count(&self, kind: Kind) -> u32 {
        self.buffers[kind as usize].next
    }

    pub fn push(&mut self, kind: Kind, row: &impl Serialize) -> Result<u32> {
        // JSON escapes embedded newlines, including the source line endings.
        let row = serde_json::to_vec(row)?;
        ensure!(row.len() < MAX_BYTES, "{kind:?} record exceeds 64 MiB");
        let buf = &self.buffers[kind as usize];
        if buf.next - buf.first == PAGE_ROWS || buf.data.len() + row.len() + 1 > PAGE_BYTES {
            self.flush(kind)?;
        }
        let buf = &mut self.buffers[kind as usize];
        let id = buf.next;
        buf.next = id.checked_add(1).context("arena exceeds u32 IDs")?;
        buf.data.extend(row);
        buf.data.push(b'\n');
        Ok(id)
    }

    fn flush(&mut self, kind: Kind) -> Result<()> {
        let buf = &mut self.buffers[kind as usize];
        if buf.data.is_empty() {
            return Ok(());
        }
        let hash: Hash = Sha256::digest(&buf.data).into();
        if self.blobs.get(hash)?.is_none() {
            let compressed = zstd::bulk::compress(&buf.data, 3)?;
            self.blobs.insert(hash, compressed.as_slice())?;
        }
        self.directory
            .insert((self.snapshot, kind as u8, buf.first), hash)?;
        buf.data.clear();
        buf.first = buf.next;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        for kind in KINDS {
            self.flush(kind)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Page {
    first: u32,
    data: Vec<u8>,
    starts: Vec<usize>,
}

impl Page {
    fn row(&self, id: u32) -> Option<&[u8]> {
        let idx = id.checked_sub(self.first)? as usize;
        let end = *self.starts.get(idx + 1)?;
        Some(&self.data[self.starts[idx]..end])
    }
}

pub(crate) struct Decoder {
    snapshot: u64,
    directory: ReadOnlyTable<Key, Hash>,
    blobs: ReadOnlyTable<Hash, &'static [u8]>,
    // Keep one page per kind so following an op's operands won't evict its siblings.
    cache: [Mutex<Page>; KINDS.len()],
}

impl Decoder {
    pub fn new(tx: &ReadTransaction, snapshot: u64) -> Result<Self> {
        Ok(Self {
            snapshot,
            directory: tx.open_table(DIRECTORY)?,
            blobs: tx.open_table(BLOBS)?,
            cache: Default::default(),
        })
    }

    pub fn get<T: DeserializeOwned>(&self, kind: Kind, id: u32) -> Result<T> {
        let mut page = self.cache[kind as usize].lock().unwrap();
        if page.row(id).is_none() {
            let key = |n| (self.snapshot, kind as u8, n);
            let (start, digest) = self
                .directory
                .range(key(0)..=key(id))?
                .next_back()
                .transpose()?
                .context("missing page")?;
            let hash = digest.value();
            let blob = self.blobs.get(hash)?.context("missing page data")?;
            let mut data = Vec::new();
            zstd::stream::read::Decoder::new(blob.value())?
                .take(MAX_BYTES as u64 + 1)
                .read_to_end(&mut data)?;
            ensure!(
                data.len() <= MAX_BYTES && Sha256::digest(&data)[..] == hash,
                "corrupt {kind:?} page at {}",
                start.value().2
            );
            let starts = std::iter::once(0)
                .chain(
                    data.iter()
                        .enumerate()
                        .filter_map(|(i, b)| (*b == b'\n').then_some(i + 1)),
                )
                .collect();
            *page = Page {
                first: start.value().2,
                data,
                starts,
            };
        }
        let row = page
            .row(id)
            .with_context(|| format!("missing {kind:?} {id}"))?;
        Ok(serde_json::from_slice(row)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Database,
        model::{Model, OpInfo},
    };
    use redb::{ReadableDatabase, ReadableTableMetadata};

    #[test]
    fn share_pages_and_read_only_the_page_requested() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let db = Database::open(file.path())?;
        let model = Model {
            ops: vec![OpInfo::default()],
            ..Default::default()
        };
        let text = "first\n".repeat(PAGE_ROWS as usize) + "last\n";
        let id = db.import_model(text.as_bytes(), &model)?;
        db.import_model(text.as_bytes(), &model)?;

        let hash = {
            let tx = db.0.begin_read()?;
            let pages = tx.open_table(DIRECTORY)?;
            assert_eq!(pages.len()?, 6);
            assert_eq!(tx.open_table(BLOBS)?.len()?, 3);
            pages.get((id.0, Kind::Line as u8, 0))?.unwrap().value()
        };

        // Damage the first source page. Opening the snapshot and seeking to
        // the last line must still work. Checking the first line must fail.
        let tx = db.0.begin_write()?;
        let bad = zstd::bulk::compress(b"wrong\n", 1)?;
        tx.open_table(BLOBS)?.insert(hash, bad.as_slice())?;
        tx.commit()?;
        let ir = db.snapshot(id)?;
        assert_eq!(ir.line(PAGE_ROWS + 1)?, "last\n");
        assert!(ir.line(1).unwrap_err().to_string().contains("corrupt"));
        Ok(())
    }
}
