//! Optional compiler metadata in a snapshot database. A pass occurrence has
//! its own ordinal even when its contents reuse a previous snapshot.
use super::*;
use redb::TableHandle;
use std::collections::BTreeMap;

const MANIFEST: TableDefinition<&str, &[u8]> = TableDefinition::new("compilation");
const CODE: TableDefinition<&str, &[u8]> = TableDefinition::new("machine_code_ranges");
const REVISION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Host,
    Device,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pass {
    pub side: Side,
    pub name: String,
    pub snapshot: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Image {
    pub name: String,
    pub kind: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub architecture: String,
    pub entries: Vec<String>,
    pub ptx: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Compilation {
    pub id: String,
    pub name: String,
    pub target: String,
    pub compiler: String,
    pub configuration: BTreeMap<String, String>,
    pub passes: Vec<Pass>,
    /// All linked images produced by this compiler invocation.
    pub images: Vec<Image>,
    pub device: Option<Device>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineRange {
    pub start: u64,
    pub end: u64,
    pub op: u32,
    pub line: u32,
    pub column: u32,
    pub instructions: u32,
}

fn validate(c: &Compilation, tx: &ReadTransaction) -> Result<()> {
    ensure!(
        !c.id.is_empty() && !c.name.is_empty() && !c.passes.is_empty(),
        "incomplete compilation manifest"
    );
    let digest = |s: &str| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    for image in &c.images {
        ensure!(
            !image.name.is_empty() && digest(&image.sha256),
            "invalid image identity"
        );
    }
    let snapshots = tx.open_table(SNAPSHOTS)?;
    let mut digests = BTreeMap::new();
    for p in &c.passes {
        ensure!(!p.name.is_empty(), "unnamed pass");
        ensure!(
            digest(&p.sha256) && *digests.entry(p.snapshot).or_insert(&p.sha256) == &p.sha256,
            "invalid or inconsistent snapshot digest"
        );
        summary(&snapshots, SnapshotId(p.snapshot))?;
    }
    if let Some(d) = &c.device {
        ensure!(digest(&d.sha256), "invalid PTX digest");
        summary(&snapshots, SnapshotId(d.ptx))?;
    }
    Ok(())
}

impl Database {
    /// Write the manifest last, before closing and publishing the file.
    /// Machine coordinates refer to the final host pass. Read them by symbol.
    pub fn finish_compilation(
        &self,
        c: &Compilation,
        ranges: &BTreeMap<String, Vec<MachineRange>>,
        ptx_map: Option<&[u8]>,
    ) -> Result<()> {
        let read = self.0.begin_read()?;
        validate(c, &read)?;
        ensure!(
            ptx_map.is_none() || c.device.is_some(),
            "PTX map without device module"
        );
        let host = c.passes.iter().rev().find(|p| p.side == Side::Host);
        let snapshot = host
            .map(|p| Snapshot::load(&read, SnapshotId(p.snapshot)))
            .transpose()?;
        let tx = self.0.begin_write()?;
        {
            let mut manifest = tx.open_table(MANIFEST)?;
            ensure!(
                manifest.get("manifest")?.is_none(),
                "compilation already sealed"
            );
            manifest.insert("manifest", serde_json::to_vec(&(REVISION, c))?.as_slice())?;
            if let Some(data) = ptx_map {
                manifest.insert("ptx-map", zstd::bulk::compress(data, 1)?.as_slice())?;
            }
            let mut code = tx.open_table(CODE)?;
            for (symbol, entries) in ranges {
                ensure!(!symbol.is_empty(), "unnamed machine function");
                let s = snapshot
                    .as_ref()
                    .context("machine code without a host pass")?;
                let mut end = 0;
                for r in entries {
                    ensure!(
                        r.start >= end && r.end > r.start && r.instructions > 0,
                        "invalid instruction range in {symbol}"
                    );
                    ensure!(
                        r.op < s.summary().ops
                            && (1..=s.summary().lines).contains(&r.line)
                            && r.column > 0,
                        "invalid instruction position in {symbol}"
                    );
                    end = r.end;
                }
                code.insert(
                    symbol.as_str(),
                    zstd::bulk::compress(&serde_json::to_vec(entries)?, 1)?.as_slice(),
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

/// All reads on this handle see the same compilation, including after an
/// atomic replacement of the file at its original path.
pub struct Artifact {
    tx: ReadTransaction,
    pub compilation: Compilation,
}
impl Artifact {
    /// A generic snapshot archive has no compilation and returns None.
    pub fn open(path: impl AsRef<Path>) -> Result<Option<Self>> {
        let db = builder().open_read_only(path)?;
        let tx = db.begin_read()?;
        check_format(&tx)?;
        if !tx.list_tables()?.any(|t| t.name() == MANIFEST.name()) {
            return Ok(None);
        }
        let table = tx.open_table(MANIFEST)?;
        let (revision, compilation): (u32, Compilation) = serde_json::from_slice(
            table
                .get("manifest")?
                .context("missing compilation manifest")?
                .value(),
        )?;
        ensure!(
            revision == REVISION,
            "unsupported compilation revision {revision}"
        );
        validate(&compilation, &tx)?;
        Ok(Some(Self { tx, compilation }))
    }
    pub fn summary(&self, id: SnapshotId) -> Result<Summary> {
        summary(&self.tx.open_table(SNAPSHOTS)?, id)
    }
    pub fn snapshot(&self, id: SnapshotId) -> Result<Snapshot> {
        Snapshot::load(&self.tx, id)
    }
    pub fn ranges(&self, symbol: &str) -> Result<Vec<MachineRange>> {
        let table = self.tx.open_table(CODE)?;
        let Some(row) = table.get(symbol)? else {
            return Ok(vec![]);
        };
        Ok(serde_json::from_reader(zstd::Decoder::new(row.value())?)?)
    }
    pub fn ptx_map(&self) -> Result<Option<Vec<u8>>> {
        let table = self.tx.open_table(MANIFEST)?;
        table
            .get("ptx-map")?
            .map(|data| Ok(zstd::decode_all(data.value())?))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Model, OpInfo, Pos};
    use sha2::{Digest, Sha256};

    fn hash(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn publish(path: &Path, name: &str) -> Result<()> {
        let tmp = path.with_extension("new");
        let db = Database::open(&tmp)?;
        let source = name.as_bytes();
        let model = Model {
            ops: vec![OpInfo {
                opid: name.into(),
                pos: Some(Pos { line: 1, column: 1 }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let snapshot = db.import_model(source, &model)?.0;
        let ptx = db.import_source(&b"ptx"[..])?.0;
        let pass = Pass {
            name: "initial".into(),
            side: Side::Host,
            snapshot,
            sha256: hash(source),
        };
        let mut c = Compilation {
            id: name.into(),
            name: name.into(),
            compiler: "test".into(),
            target: "host".into(),
            configuration: Default::default(),
            passes: vec![
                pass.clone(),
                Pass {
                    name: "noop".into(),
                    ..pass
                },
            ],
            images: vec![],
            device: Some(Device {
                architecture: "sm_80".into(),
                entries: vec!["f".into()],
                ptx,
                sha256: hash(b"ptx"),
            }),
        };
        let mut ranges = BTreeMap::from([(
            "f".into(),
            vec![MachineRange {
                start: 0,
                end: 4,
                op: 0,
                line: 1,
                column: 1,
                instructions: 1,
            }],
        )]);
        ranges.get_mut("f").unwrap()[0].end = 0;
        assert!(db.finish_compilation(&c, &ranges, None).is_err());
        ranges.get_mut("f").unwrap()[0].end = 4;
        c.passes[1].snapshot = u64::MAX;
        assert!(db.finish_compilation(&c, &ranges, None).is_err());
        c.passes[1].snapshot = snapshot;
        db.finish_compilation(&c, &ranges, Some(b"{}"))?;
        assert!(db.finish_compilation(&c, &ranges, None).is_err());
        drop(db);
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    #[test]
    fn pinned_reader_survives_replacement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("program.pldb");
        drop(Database::open(&path)?);
        assert!(Artifact::open(&path)?.is_none());
        publish(&path, "first")?;
        let first = Artifact::open(&path)?.unwrap();
        publish(&path, "second")?;
        let second = Artifact::open(&path)?.unwrap();
        for (artifact, name) in [(first, "first"), (second, "second")] {
            assert_eq!(artifact.compilation.id, name);
            let passes = &artifact.compilation.passes;
            assert_eq!(passes.len(), 2);
            assert_eq!(passes[0].snapshot, passes[1].snapshot);
            let id = SnapshotId(passes[0].snapshot);
            assert_eq!(artifact.snapshot(id)?.line(1)?, name);
            assert_eq!(artifact.summary(id)?.ops, 1);
            assert_eq!(artifact.ranges("f")?[0].end, 4);
            assert!(artifact.ranges("absent")?.is_empty());
            assert_eq!(artifact.ptx_map()?.unwrap(), b"{}");
        }
        Ok(())
    }
}
