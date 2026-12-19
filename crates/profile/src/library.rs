//! The inspector owns pass ordering and measurements. pliron-db owns immutable IR.
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Seek, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use pliron_db::{
    Database, Snapshot, SnapshotId,
    artifact::{Artifact, Side},
};
pub type LineProfile = HashMap<u32, BTreeMap<String, f64>>;
use pliron_inspect_protocol::trace::parse_part_marker;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

pub struct Library {
    pub(crate) report_cache: crate::report::Cache,
    root: PathBuf,
    db: Database,
    known: HashMap<String, u64>,
    pub versions: Vec<Version>,
}

#[derive(Clone)]
pub struct Version {
    pub source: PathBuf,
    pub name: String,
    pub modified: SystemTime,
    pub detail: String,
    pub archive: Option<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Build {
    pub source: PathBuf,
    pub name: String,
    pub target: String,
    pub steps: Vec<Step>,
    pub measured: Option<usize>,
    #[serde(skip)]
    dir: Option<PathBuf>,
    #[serde(skip)]
    pub(crate) runs_dir: PathBuf,
    #[serde(skip)]
    pub compilation_sha256: String,
    #[serde(skip)]
    pub artifact: Option<Arc<Artifact>>,
    #[serde(skip)]
    pub runs: Vec<crate::Run>,
    #[serde(skip)]
    pub selected_run: Option<usize>,
    #[serde(skip)]
    pub metric: String,
    #[serde(skip)]
    legacy: (Option<usize>, Vec<bool>),
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Step {
    pub label: String,
    pub id: u64,
    pub lines: u32,
    pub profiled: bool,
    digest: String,
}

#[derive(Deserialize)]
struct Header {
    name: String,
    target: Option<String>,
    bpgo: Option<Profile>,
}

type Metrics = BTreeMap<String, f64>;

#[derive(Default, Deserialize)]
struct Profile {
    #[serde(default)]
    snapshots: HashMap<usize, Vec<(u32, u32, Metrics)>>,
    timeline: Option<Samples>,
}

#[derive(Serialize, Deserialize)]
pub struct Samples {
    pub snapshot: usize,
    pub time: Vec<u64>,
    pub line: Vec<u32>,
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
}

fn write(path: &Path, data: &impl Serialize) -> Result<()> {
    let mut file = BufWriter::new(File::create(path)?);
    serde_json::to_writer(&mut file, data)?;
    file.flush()?;
    Ok(())
}

pub fn filename(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn modified(path: &Path) -> SystemTime {
    path.metadata()
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn target_directory(root: &Path) -> PathBuf {
    // Cargo resolves workspace members, .cargo/config.toml and CARGO_TARGET_DIR.
    if root.join("Cargo.toml").is_file()
        && let Ok(out) = std::process::Command::new("cargo")
            .current_dir(root)
            .args(["metadata", "--offline", "--no-deps", "--format-version=1"])
            .output()
        && out.status.success()
        && let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        && let Some(path) = meta["target_directory"].as_str()
    {
        return PathBuf::from(path);
    }
    root.join("target")
}

fn subdirs(path: &Path) -> Result<Vec<PathBuf>> {
    let mut result = vec![];
    for item in fs::read_dir(path)? {
        let item = item?;
        if item.file_type()?.is_dir() {
            result.push(item.path());
        }
    }
    Ok(result)
}

impl Library {
    pub fn open(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root)?;
        let db = Database::open(root.join("ir.pldb"))?;
        let mut library = Self {
            report_cache: Default::default(),
            root,
            db,
            known: HashMap::new(),
            versions: vec![],
        };
        for item in fs::read_dir(&library.root)? {
            let path = item?.path();
            if path.join("build.json").is_file() && filename(&path).starts_with("build-") {
                library.register(&path)?;
            }
        }
        library.sort();
        Ok(library)
    }

    fn register(&mut self, dir: &Path) -> Result<()> {
        let path = dir.join("build.json");
        let build: Build = read(&path).with_context(|| path.display().to_string())?;
        for step in &build.steps {
            self.known.insert(step.digest.clone(), step.id);
        }

        self.versions.push(Version {
            source: build.source,
            name: build.name,
            modified: modified(&path),
            detail: format!(
                "{} {}   {}   {}",
                build.steps.len(),
                if build.steps.len() == 1 {
                    "snapshot"
                } else {
                    "snapshots"
                },
                build.target,
                if build.measured.is_some() {
                    "timeline"
                } else {
                    ""
                }
            ),
            archive: Some(dir.into()),
        });
        Ok(())
    }

    fn sort(&mut self) {
        self.versions.sort_by_key(|v| std::cmp::Reverse(v.modified));
    }

    /// Discover legacy traces and Cargo profile or target-triple/profile
    /// publication directories. Never walk dependency or incremental trees.
    pub fn discover(&mut self, root: &Path) -> Result<()> {
        let nested = root.join(".crabbit-traces");
        let mut dirs = vec![root.to_owned()];
        if nested.is_dir() {
            dirs.extend(subdirs(&nested)?);
            dirs.push(nested);
        } else {
            dirs.extend(subdirs(root)?);
        }
        let target = target_directory(root);
        let target = if target.is_dir() {
            target.as_path()
        } else {
            root
        };
        let cargo_target =
            target != root || root.ends_with("target") || root.join("CACHEDIR.TAG").is_file();
        for profile in subdirs(target)? {
            let direct = profile.join("pliron");
            if direct.is_dir() {
                dirs.push(direct);
            }
            if !cargo_target
                || profile.join("deps").is_dir()
                || profile
                    .file_name()
                    .is_some_and(|n| n == "deps" || n == "incremental" || n == "build")
            {
                continue;
            }
            for child in subdirs(&profile)? {
                let dir = child.join("pliron");
                if dir.is_dir() {
                    dirs.push(dir);
                }
            }
        }
        dirs.sort();
        dirs.dedup();
        self.versions.retain(|v| v.archive.is_some());
        // Versions are newest first, including when several builds have the same path.
        let saved: HashMap<_, _> = self
            .versions
            .iter()
            .rev()
            .map(|v| (v.source.clone(), v.modified))
            .collect();
        for dir in dirs {
            for item in fs::read_dir(&dir)? {
                let source = item?.path();
                if source.is_file()
                    && matches!(
                        source.extension().and_then(|x| x.to_str()),
                        Some("crt" | "plir" | "pldb" | "ptx")
                    )
                    && saved.get(&source).is_none_or(|t| *t < modified(&source))
                {
                    self.versions.push(Version {
                        modified: modified(&source),
                        name: if dir.ends_with("pliron") {
                            filename(&source)
                        } else {
                            filename(&dir)
                        },
                        detail: "Open to inspect".into(),
                        source,
                        archive: None,
                    });
                }
            }
        }
        self.sort();
        Ok(())
    }

    pub fn load(&mut self, path: &Path) -> Result<Build> {
        let mut build = self.load_input(path)?;
        if let Some(dir) = &build.dir {
            build.runs_dir = dir.join("runs");
            build.compilation_sha256 = filename(dir).trim_start_matches("build-").to_owned();
        } else {
            build.compilation_sha256 = crate::file_digest(&build.source)?;
            if let Some(artifact) = &build.artifact {
                ensure!(
                    Artifact::open(&build.source)?
                        .is_some_and(|current| current.compilation.id == artifact.compilation.id),
                    "compilation replaced while opening"
                );
            }
            build.runs_dir = self
                .root
                .join(format!("external-{}", build.compilation_sha256));
        }
        build.legacy = (
            build.measured,
            build.steps.iter().map(|s| s.profiled).collect(),
        );
        if build.runs_dir.is_dir() {
            for item in fs::read_dir(&build.runs_dir)? {
                let dir = item?.path();
                if filename(&dir).starts_with("run-") && dir.is_dir() {
                    let mut run: crate::Run = read(&dir.join("run.json"))?;
                    ensure!(
                        run.compilation_sha256 == build.compilation_sha256,
                        "recording belongs to a different compilation"
                    );
                    run.dir = dir;
                    build.runs.push(run);
                }
            }
            build.runs.sort_by_key(|run| modified(&run.dir));
        }
        build.select_run(build.runs.len().checked_sub(1));
        Ok(build)
    }

    fn load_input(&mut self, path: &Path) -> Result<Build> {
        if path.is_dir()
            && self
                .versions
                .iter()
                .any(|v| v.archive.as_deref() == Some(path))
        {
            return Build::archived(path);
        }
        let path = path
            .canonicalize()
            .with_context(|| path.display().to_string())?;
        if path.extension().is_some_and(|ext| ext == "pldb") {
            let artifact = Artifact::open(&path)?.map(Arc::new);
            let mut steps = Vec::new();
            let mut name = filename(&path);
            let mut target = "Read only".to_owned();
            if let Some(artifact) = &artifact {
                let c = &artifact.compilation;
                name = c.name.clone();
                target = c.target.clone();
                // Keep adjacent comparisons within the same pipeline. The
                // manifest preserves the compiler's interleaved execution order.
                for side in [Side::Host, Side::Device] {
                    for pass in c.passes.iter().filter(|pass| pass.side == side) {
                        steps.push(Step {
                            label: pass.name.clone(),
                            id: pass.snapshot,
                            lines: artifact.summary(SnapshotId(pass.snapshot))?.lines,
                            profiled: false,
                            digest: pass.sha256.clone(),
                        });
                    }
                }
                if let Some(device) = &c.device {
                    steps.push(Step {
                        label: format!("PTX · {}", device.architecture),
                        id: device.ptx,
                        lines: artifact.summary(SnapshotId(device.ptx))?.lines,
                        profiled: false,
                        digest: device.sha256.clone(),
                    });
                }
            } else {
                steps.extend(
                    Database::list_snapshots(&path)?
                        .into_iter()
                        .map(|(id, info)| Step {
                            id: id.0,
                            label: format!("Snapshot {} · {} ops", id.0, info.ops),
                            lines: info.lines,
                            profiled: false,
                            digest: String::new(),
                        }),
                );
            }
            ensure!(!steps.is_empty(), "No snapshots in this database");
            return Ok(Build {
                name,
                artifact,
                source: path,
                steps,
                dir: None,
                runs_dir: Default::default(),
                compilation_sha256: String::new(),
                runs: vec![],
                selected_run: None,
                metric: String::new(),
                legacy: Default::default(),
                measured: None,
                target,
            });
        }
        let mut input = File::open(&path)?;
        let mut hash = Sha256::new();
        io::copy(&mut input, &mut hash)?;
        let digest = format!("{:x}", hash.finalize());
        let dest = self.root.join(format!("build-{digest}"));
        if dest.exists() {
            return Build::archived(&dest);
        }
        input.rewind()?;
        let tmp = tempfile::tempdir_in(&self.root)?;
        let mut build = Build {
            artifact: None,
            name: filename(&path),
            source: path.clone(),
            target: String::new(),
            steps: vec![],
            measured: None,
            dir: None,
            runs_dir: Default::default(),
            compilation_sha256: String::new(),
            runs: vec![],
            selected_run: None,
            metric: String::new(),
            legacy: Default::default(),
        };
        if path.extension().is_some_and(|x| x == "crt") {
            let mut reader = BufReader::new(input);
            let meta =
                Header::deserialize(&mut serde_json::Deserializer::from_reader(&mut reader))?;
            build.name = meta.name;
            build.target = meta.target.unwrap_or_default();
            let mut profile = meta.bpgo.unwrap_or_default();
            if let Some(t) = profile.timeline.take() {
                ensure!(t.time.len() == t.line.len(), "Invalid timeline lengths");
                build.measured = Some(t.snapshot);
                write(&tmp.path().join("timeline.json"), &t)?;
            }
            // Match CrabbitTraceFile's newline normalization, retaining only one dump.
            let mut label = None;
            let mut buf = String::new();
            let mut line = String::new();
            loop {
                line.clear();
                let eof = reader.read_line(&mut line)? == 0;
                let next = parse_part_marker(&line);
                if eof || next.is_some() {
                    if let Some(old) = label.take() {
                        let n = build.steps.len();
                        let bytes = buf.trim_matches('\n').as_bytes();
                        let mut step =
                            self.store(old, format!("{:x}", Sha256::digest(bytes)), bytes)?;
                        if let Some(rows) = profile.snapshots.remove(&n) {
                            let mut heat = LineProfile::new();
                            for (line, _, metrics) in rows {
                                for (name, value) in metrics {
                                    *heat.entry(line).or_default().entry(name).or_default() +=
                                        value;
                                }
                            }
                            write(&tmp.path().join(format!("{n}.json")), &heat)?;
                            step.profiled = true;
                        }
                        build.steps.push(step);
                        buf.clear();
                    }
                    if eof {
                        break;
                    }
                    label = next;
                } else if label.is_some() || !line.trim().is_empty() {
                    label.get_or_insert_with(|| "part 1".into());
                    buf.push_str(line.trim_end_matches(['\r', '\n']));
                    buf.push('\n');
                }
            }
            ensure!(!build.steps.is_empty(), "No IR dumps in this trace");
            ensure!(
                build.measured.is_none_or(|i| i < build.steps.len()),
                "Timeline refers to a missing pass"
            );
        } else {
            build
                .steps
                .push(self.store("Source".into(), digest, input)?);
        }
        write(&tmp.path().join("build.json"), &build)?;
        fs::rename(tmp.path(), &dest)?;
        self.versions
            .retain(|v| v.archive.is_some() || v.source != build.source);
        self.register(&dest)?;
        self.sort();
        build.dir = Some(dest);
        Ok(build)
    }

    fn store(&mut self, label: String, digest: String, bytes: impl io::Read) -> Result<Step> {
        let id = match self.known.get(&digest) {
            Some(id) => SnapshotId(*id),
            None => {
                let id = self.db.import_source(bytes)?;
                self.known.insert(digest.clone(), id.0);
                id
            }
        };
        Ok(Step {
            label,
            id: id.0,
            digest,
            lines: self.db.snapshot(id)?.summary().lines,
            profiled: false,
        })
    }

    pub fn snapshot(&self, build: &Build, n: usize) -> Result<Snapshot> {
        let id = SnapshotId(build.steps[n].id);
        if let Some(artifact) = &build.artifact {
            artifact.snapshot(id)
        } else if build.dir.is_some() {
            self.db.snapshot(id)
        } else {
            Snapshot::open(&build.source, id)
        }
    }

    pub fn index(&self, build: &Build, id: SnapshotId, model: File) -> Result<Snapshot> {
        ensure!(
            build.dir.is_some(),
            "External databases are read only. Open the original IR to add an index."
        );
        self.db.index_json(id, model)?;
        self.db.snapshot(id)
    }
}

impl Build {
    pub fn host_len(&self) -> usize {
        self.artifact.as_ref().map_or(self.steps.len(), |a| {
            a.compilation
                .passes
                .iter()
                .filter(|p| p.side == Side::Host)
                .count()
        })
    }
    pub fn host_last(&self) -> usize {
        self.host_len().saturating_sub(1)
    }
    pub fn ptx_step(&self) -> Option<usize> {
        self.artifact
            .as_ref()?
            .compilation
            .device
            .as_ref()
            .map(|_| self.steps.len() - 1)
    }
    pub fn previous_step(&self, step: usize) -> Option<usize> {
        if step == self.host_len() || Some(step) == self.ptx_step() {
            None
        } else {
            step.checked_sub(1)
        }
    }

    pub fn run(&self) -> Option<&crate::Run> {
        self.selected_run.and_then(|i| self.runs.get(i))
    }

    /// GPU line maps target the numbered LLVM snapshot, which may precede
    /// the final mid-end pass.
    pub fn analysis_step(&self) -> usize {
        self.run()
            .filter(|r| matches!(r.collector, crate::Collector::Nsight))
            .and_then(|r| r.steps.first().copied())
            .filter(|s| *s < self.steps.len())
            .unwrap_or_else(|| self.host_last())
    }

    pub fn select_run(&mut self, index: Option<usize>) {
        self.selected_run = index.filter(|i| *i < self.runs.len());
        if let Some(i) = self.selected_run {
            let run = &self.runs[i];
            self.measured = run.timeline;
            self.metric = [
                "gpu.samples",
                "gpu.instructions",
                "gpu.duration.ns",
                "cycles",
                "blocked.ns",
                "runnable.ns",
                "allocated.bytes",
                "instructions",
            ]
            .into_iter()
            .find(|k| run.metrics.iter().any(|m| m == k))
            .map(String::from)
            .or_else(|| run.metrics.first().cloned())
            .unwrap_or_default();
            for (step, s) in self.steps.iter_mut().enumerate() {
                s.profiled = run.steps.contains(&step);
            }
        } else {
            self.measured = self.legacy.0;
            self.metric = "cycles".into();
            for (s, p) in self.steps.iter_mut().zip(&self.legacy.1) {
                s.profiled = *p;
            }
        }
    }

    pub fn read_only(&self) -> bool {
        self.dir.is_none()
    }

    fn archived(path: &Path) -> Result<Self> {
        let mut build: Self = read(&path.join("build.json"))?;
        ensure!(
            !build.steps.is_empty() && build.measured.is_none_or(|n| n < build.steps.len()),
            "Invalid archive manifest"
        );
        build.dir = Some(path.into());
        Ok(build)
    }

    pub fn profile(&self, n: usize) -> Result<LineProfile> {
        if let Some(run) = self.run() {
            return run.profile(n);
        }
        if self.steps[n].profiled {
            read(&self.dir.as_ref().unwrap().join(format!("{n}.json")))
        } else {
            Ok(LineProfile::new())
        }
    }

    pub fn samples(&self) -> Result<Samples> {
        if let Some(run) = self.run() {
            return run.samples(&self.metric);
        }
        read(
            &self
                .dir
                .as_ref()
                .context("No timeline")?
                .join("timeline.json"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pliron_inspect_protocol::trace::CrabbitTraceFile;

    #[test]
    fn archived_versions_reuse_ir_and_keep_attribution_separate() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("lib");
        let path = tmp.path().join("run.crt");
        let dumps =
            "\r\n--- crabbit initial ---\r\n\r\nα\r\nb\r\n\r\n--- crabbit pass ---\r\nα\r\nb\r\n";
        fs::write(&path, format!(r#"{{"name":"x","kind":"test"}}{dumps}"#))?;
        let mut lib = Library::open(dir.clone())?;
        let build = lib.load(&path)?;
        let original = CrabbitTraceFile::read(&path)?;
        for (n, dump) in original.ir_dumps.iter().enumerate() {
            assert_eq!(build.steps[n].label, dump.label);
            let s = lib.snapshot(&build, n)?;
            assert_eq!(
                s.text(pliron_db::SourceSpan {
                    start: 0,
                    end: s.summary().bytes
                })?,
                dump.ir
            );
        }
        assert_eq!(build.steps[0].id, build.steps[1].id);
        let profile = serde_json::json!({"name":"x","kind":"test","bpgo":{
            "snapshots":{"1":[[2,1,{"cycles":3}],[2,4,{"cycles":4}]]},
            "timeline":{"snapshot":1,"time":[0,4,7],"line":[2,0,2]}
        }});
        fs::write(&path, format!("{profile:#}{dumps}"))?;
        let measured = lib.load(&path)?;
        assert_eq!(measured.steps[0].id, build.steps[0].id);
        assert_eq!(lib.db.snapshots()?.count(), 1);
        assert!(build.profile(1)?.is_empty());
        fs::remove_file(&path)?;
        drop(lib);
        let mut lib = Library::open(dir)?;
        assert_eq!(lib.versions.len(), 2);
        let offline = lib.load(measured.dir.as_ref().unwrap())?;
        assert_eq!(offline.measured, Some(1));
        assert_eq!(offline.samples()?.line, [2, 0, 2]);
        assert_eq!(offline.profile(1)?[&2]["cycles"], 7.);
        assert!(offline.profile(0)?.is_empty());
        Ok(())
    }

    #[test]
    fn discover_before_import_and_preserve_source_bytes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let folder = tmp.path().join(".crabbit-traces/ir");
        fs::create_dir_all(&folder)?;
        let path = folder.join("large.plir");
        fs::write(&path, "first\r\nπ\n")?;
        let mut lib = Library::open(tmp.path().join("lib"))?;
        lib.discover(tmp.path())?;
        assert_eq!(lib.versions.len(), 1);
        assert_eq!(lib.db.snapshots()?.count(), 0);
        let b = lib.load(&path)?;
        let s = lib.snapshot(&b, 0)?;
        assert_eq!(s.line(1)?, "first\r\n");
        assert_eq!(s.line(2)?, "π\n");
        lib.load(&path)?;
        assert_eq!(lib.db.snapshots()?.count(), 1);
        Ok(())
    }
}
