//! Recorded observations and derived profiles live outside the immutable compilation.
mod backward;
pub mod collect;
mod ebpf;
mod heap;
mod ir;
pub mod library;
pub mod nsight;
mod perf;
pub mod query;
pub mod report;

use anyhow::{Context, Result, ensure};
use object::{Object, ObjectSection, ObjectSegment, ObjectSymbol};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, BufReader},
    path::{Path, PathBuf},
};

use library::{Build, Library, LineProfile, Samples};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, clap::ValueEnum)]
pub enum Collector {
    Perf,
    Ebpf,
    Heaptrack,
    Stat,
    #[value(alias = "ncu", alias = "nsight-compute")]
    Nsight,
}

/// Supplied by the compiler/linker when available. Offsets are function-relative.
#[derive(Deserialize, Default)]
pub struct CodeMap {
    pub binary_sha256: String,
    pub compilation_sha256: String,
    pub steps: Vec<String>,
    pub ranges: Vec<CodeRange>,
}
#[derive(Deserialize)]
pub struct CodeRange {
    pub symbol: String,
    pub start: u64,
    pub end: u64,
    pub line: u32,
    #[serde(default)]
    pub column: Option<u32>,
    #[serde(default)]
    pub instructions: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    pub collector: Collector,
    pub binary_sha256: String,
    pub compilation_sha256: String,
    pub recording_sha256: String,
    pub build_id: String,
    pub events: u64,
    pub mapped: u64,
    pub metrics: Vec<String>,
    #[serde(default)]
    pub totals: BTreeMap<String, f64>,
    pub steps: Vec<usize>,
    pub stops: BTreeMap<String, String>,
    pub diagnostics: BTreeMap<String, u64>,
    pub timeline: Option<usize>,
    pub analysis_version: u32,
    #[serde(skip)]
    pub dir: PathBuf,
}

pub fn file_digest(file: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    io::copy(&mut File::open(file)?, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

pub fn library_path() -> Result<PathBuf> {
    Ok(dirs::data_local_dir()
        .context("Specify --library DIR")?
        .join("pliron-inspect/native"))
}

struct Image {
    sha: String,
    id: Vec<u8>,
    // File offsets from perf's mmap records, translated through executable segments.
    symbols: BTreeMap<u64, (u64, String)>,
}
impl Image {
    fn read(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).with_context(|| path.display().to_string())?;
        let file = object::File::parse(&*bytes)?;
        let mut symbols = BTreeMap::new();
        for sym in file.symbols().chain(file.dynamic_symbols()) {
            if sym.kind() != object::SymbolKind::Text || !sym.is_definition() {
                continue;
            }
            let Ok(name) = sym.name() else { continue };
            for seg in file.segments() {
                let (base, len) = seg.file_range();
                if let Some(d) = sym
                    .address()
                    .checked_sub(seg.address())
                    .filter(|d| *d < len)
                {
                    // Crabbit emits size-zero STT_FUNC symbols. Bound them by the
                    // section end and the next symbol. The code map then rejects padding.
                    let size = if sym.size() != 0 {
                        sym.size()
                    } else {
                        sym.section_index()
                            .and_then(|i| file.section_by_index(i).ok())
                            .and_then(|sec| {
                                sec.address()
                                    .checked_add(sec.size())?
                                    .checked_sub(sym.address())
                            })
                            .unwrap_or(0)
                    };
                    symbols
                        .entry(base + d)
                        .or_insert_with(|| (size, name.to_string()));
                    break;
                }
            }
        }
        Ok(Self {
            sha: format!("{:x}", Sha256::digest(&bytes)),
            id: file.build_id()?.unwrap_or_default().to_vec(),
            symbols,
        })
    }
    fn resolve(&self, offset: u64) -> Option<(&str, u64)> {
        let (&start, (size, name)) = self.symbols.range(..=offset).next_back()?;
        (offset - start < *size).then_some((name, offset - start))
    }
}

#[derive(Default)]
struct Event<'a> {
    kind: &'a str,
    value: u64,
    time: Option<u64>,
    pid: Option<i32>,
    tid: Option<i32>,
    cpu: Option<u32>,
    ip: Option<u64>,
    addr: Option<u64>,
    site: Option<i64>,
    stack: Option<i64>,
    detail: Option<&'a [u8]>,
}

struct Writer<'a> {
    db: &'a Connection,
    image: &'a Image,
    diagnostics: BTreeMap<String, u64>,
    sites: HashMap<String, HashMap<Option<u64>, i64>>,
}
impl Writer<'_> {
    fn note(&mut self, key: &str, count: u64) {
        *self.diagnostics.entry(key.into()).or_default() += count;
    }
    fn site(&mut self, name: &str, off: Option<u64>) -> Result<i64> {
        if let Some(id) = self.sites.get(name).and_then(|s| s.get(&off)) {
            return Ok(*id);
        }
        self.db.execute(
            "INSERT INTO site(symbol,offset) VALUES(?,?)",
            params![name, off],
        )?;
        let id = self.db.last_insert_rowid();
        self.sites.entry(name.into()).or_default().insert(off, id);
        Ok(id)
    }
    fn stack(&self, frames: &str) -> Result<i64> {
        Ok(self.db.prepare_cached("INSERT INTO stack(frames) VALUES(?) ON CONFLICT(frames) DO UPDATE SET frames=excluded.frames RETURNING id")?
            .query_row([frames],|r|r.get(0))?)
    }
    fn event(&self, e: Event<'_>) -> Result<()> {
        self.db
            .prepare_cached("INSERT INTO event VALUES(?,?,?,?,?,?,?,?,?,?,?)")?
            .execute(params![
                e.time,
                e.pid,
                e.tid,
                e.cpu,
                e.kind,
                e.value,
                e.ip.map(|v| v as i64),
                e.addr.map(|v| v as i64),
                e.site,
                e.stack,
                e.detail
            ])?;
        Ok(())
    }
}

const SCHEMA: &str = r#"
CREATE TABLE event(time_ns INTEGER,pid INTEGER,tid INTEGER,cpu INTEGER,kind TEXT,value INTEGER,
 ip INTEGER,addr INTEGER,site INTEGER,stack INTEGER,detail BLOB);
CREATE TABLE site(id INTEGER PRIMARY KEY,symbol TEXT,offset INTEGER,line INTEGER,col INTEGER);
CREATE TABLE stack(id INTEGER PRIMARY KEY,frames TEXT UNIQUE);
CREATE TABLE metadata(key TEXT,value TEXT);
CREATE TABLE health(time_ns INTEGER,kind TEXT,event_id INTEGER,count INTEGER);
CREATE TABLE cost(step INTEGER,line INTEGER,col INTEGER,metric TEXT,value REAL,PRIMARY KEY(step,line,col,metric)) WITHOUT ROWID;
CREATE TABLE origin(step INTEGER,line INTEGER,col INTEGER,parent_line INTEGER,parent_col INTEGER,rule TEXT,share REAL);
"#;

pub struct Import<'a> {
    pub collector: Collector,
    pub recording: &'a Path,
    pub binary: &'a Path,
    pub map: Option<&'a Path>,
}

impl Library {
    /// Stage a self-contained run, publishing only after the analysis succeeds.
    pub fn attach(&self, build: &Build, import: Import<'_>) -> Result<Run> {
        self.attach_recording(build, import, None)
    }

    /// A live capture records the executable identity before the process starts.
    pub fn attach_recording(
        &self,
        build: &Build,
        import: Import<'_>,
        expected_binary: Option<&str>,
    ) -> Result<Run> {
        let mut image = Image::read(import.binary)?;
        if let Some(expected) = expected_binary {
            ensure!(expected == image.sha, "executable changed during capture");
        }
        if let Some(a) = &build.artifact {
            if matches!(import.collector, Collector::Nsight) {
                ensure!(
                    a.compilation.device.is_some(),
                    "this compilation has no device module"
                );
            } else {
                ensure!(
                    build.host_len() > 0,
                    "this compilation has no host pipeline"
                );
                ensure!(
                    a.compilation.images.iter().any(|i| i.sha256 == image.sha),
                    "executable SHA-256 does not match the compilation artifact"
                );
            }
        }
        let root = &build.runs_dir;
        fs::create_dir_all(root)?;
        let tmp = tempfile::Builder::new()
            .prefix(".staging-")
            .tempdir_in(root)?;
        let raw = tmp.path().join("recording");
        fs::copy(import.recording, &raw).context("copying recording")?;
        let digest = file_digest(&raw)?;
        let gpu = matches!(import.collector, Collector::Nsight);
        let map_path = tmp.path().join("map.json");
        if let Some(path) = import.map {
            fs::copy(path, &map_path)?;
        }
        let map = if !gpu && import.map.is_some() {
            let p = &map_path;
            let m: CodeMap = serde_json::from_reader(BufReader::new(File::open(p)?))?;
            ensure!(
                m.compilation_sha256 == build.compilation_sha256,
                "code map belongs to a different compilation"
            );
            ensure!(
                m.binary_sha256 == image.sha,
                "code map and executable have different SHA-256 digests"
            );
            ensure!(
                m.steps.len() == build.steps.len(),
                "code map has the wrong number of snapshots"
            );
            if !build.read_only() {
                ensure!(
                    m.steps.iter().eq(build.steps.iter().map(|s| &s.label)),
                    "pass labels do not match this compilation"
                );
            }
            Some(m)
        } else {
            None
        };
        if matches!(import.collector, Collector::Ebpf | Collector::Heaptrack) {
            let final_ir = self.snapshot(build, build.host_last())?;
            // A library helper may be present in the linked binary but absent
            // from the compiled module. Walk up the stack to the first IR frame.
            let names = ir::symbols(&final_ir, &image)?;
            image
                .symbols
                .retain(|_, (_, symbol)| names.contains(symbol));
        }
        let db = Connection::open(tmp.path().join("profile.sqlite"))?;
        db.execute_batch("PRAGMA temp_store=FILE; PRAGMA cache_size=-16384; BEGIN;")?;
        db.execute_batch(SCHEMA)?;
        let mut writer = Writer {
            db: &db,
            image: &image,
            sites: HashMap::new(),
            diagnostics: BTreeMap::new(),
        };
        let mut gpu_step = None;
        match import.collector {
            Collector::Nsight => {
                gpu_step = nsight::read(
                    self,
                    build,
                    &mut writer,
                    &raw,
                    import.binary,
                    import.map.map(|_| map_path.as_path()),
                )?;
            }
            Collector::Perf => perf::read(&mut writer, &raw)?,
            Collector::Stat => perf::stat(&mut writer, &raw)?,
            Collector::Ebpf => ebpf::read(&mut writer, &raw)?,
            Collector::Heaptrack => heap::read(&mut writer, &raw)?,
        }
        db.execute_batch("CREATE INDEX event_site ON event(site); CREATE INDEX event_time ON event(kind,time_ns);")?;
        let mut run = Run {
            dir: PathBuf::new(),
            collector: import.collector,
            analysis_version: 2,
            binary_sha256: image.sha.clone(),
            compilation_sha256: build.compilation_sha256.clone(),
            recording_sha256: digest,
            totals: BTreeMap::new(),
            build_id: image.id.iter().map(|b| format!("{b:02x}")).collect(),
            steps: vec![],
            events: db.query_row("SELECT count(*) FROM event", [], |r| r.get(0))?,
            mapped: 0,
            diagnostics: writer.diagnostics,
            stops: BTreeMap::new(),
            metrics: vec![],
            timeline: None,
        };
        ensure!(run.events > 0, "no measurements in the recording");
        if let Some(step) = gpu_step {
            run.steps.push(step);
        }
        if !matches!(import.collector, Collector::Stat | Collector::Nsight) {
            backward::analyze(self, build, &db, map.as_ref(), &mut run)?;
        }
        db.execute_batch("CREATE INDEX child ON origin(step,line,col); CREATE INDEX parent ON origin(step,parent_line,parent_col); COMMIT")?;
        run.mapped = db.query_row(
            "SELECT count(*) FROM event e JOIN site s ON e.site=s.id WHERE s.line IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        run.metrics = db
            .prepare("SELECT DISTINCT metric FROM cost ORDER BY metric")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        run.totals = db
            .prepare("SELECT kind,total(value) FROM event GROUP BY kind")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if matches!(run.collector, Collector::Heaptrack) {
            run.totals.extend(db.prepare("SELECT key,CAST(value AS REAL) FROM metadata WHERE key IN ('live.bytes','peak.bytes')")?
                .query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,f64>(1)?)))?.collect::<rusqlite::Result<BTreeMap<_,_>>>()?);
        }
        for metric in run.totals.keys() {
            if !run.metrics.contains(metric) {
                run.metrics.push(metric.clone());
            }
        }
        if db.query_row(
            "SELECT EXISTS(SELECT 1 FROM event WHERE time_ns IS NOT NULL)",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            run.timeline = Some(build.host_last());
        }
        drop(db);
        let name = format!(
            "run-{}",
            tmp.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .trim_start_matches(".staging-")
        );
        run.dir = root.join(name);
        fs::write(
            tmp.path().join("run.json"),
            serde_json::to_vec_pretty(&run)?,
        )?;
        if build.read_only() {
            ensure!(
                file_digest(&build.source)? == build.compilation_sha256,
                "external compilation changed during analysis"
            );
        }
        fs::rename(tmp.path(), &run.dir)?;
        Ok(run)
    }
}

impl Run {
    fn open(&self) -> Result<Connection> {
        Ok(Connection::open_with_flags(
            self.dir.join("profile.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?)
    }
    pub fn profile(&self, n: usize) -> Result<LineProfile> {
        let db = self.open()?;
        let mut stmt = db
            .prepare("SELECT line,metric,sum(value) FROM cost WHERE step=? GROUP BY line,metric")?;
        let mut rows = stmt.query([n])?;
        let mut out = LineProfile::new();
        while let Some(row) = rows.next()? {
            out.entry(row.get(0)?)
                .or_default()
                .insert(row.get(1)?, row.get(2)?);
        }
        Ok(out)
    }
    fn samples(&self, kind: &str) -> Result<Samples> {
        let snapshot = self.timeline.context("No timestamped events")?;
        let db = self.open()?;
        let mut stmt=db.prepare("SELECT time_ns,coalesce(s.line,0) FROM event e LEFT JOIN site s ON s.id=e.site WHERE time_ns IS NOT NULL AND kind=? ORDER BY time_ns")?;
        let mut rows = stmt.query([kind])?;
        let mut out = Samples {
            snapshot,
            time: vec![],
            line: vec![],
        };
        let mut previous = None;
        while let Some(row) = rows.next()? {
            let t: u64 = row.get(0)?;
            out.time.push(t - previous.unwrap_or(t));
            out.line.push(row.get(1)?);
            previous = Some(t);
        }
        ensure!(!out.time.is_empty(), "No timed observations for {kind}");
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
