use super::*;
use std::io::Write;
use tempfile::tempdir;

fn test_image() -> Image {
    Image {
        sha: "abc".into(),
        id: vec![7],
        symbols: BTreeMap::from([(0, (64, "work".into()))]),
    }
}
fn database() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(SCHEMA)?;
    Ok(db)
}
fn writer<'a>(db: &'a Connection, image: &'a Image) -> Writer<'a> {
    Writer {
        db,
        image,
        diagnostics: BTreeMap::new(),
        sites: HashMap::new(),
    }
}
fn run(collector: Collector) -> Run {
    Run {
        collector,
        steps: vec![],
        dir: PathBuf::new(),
        binary_sha256: "abc".into(),
        compilation_sha256: "input".into(),
        recording_sha256: "test".into(),
        build_id: "07".into(),
        events: 0,
        mapped: 0,
        metrics: vec![],
        diagnostics: BTreeMap::new(),
        totals: BTreeMap::new(),
        stops: BTreeMap::new(),
        timeline: None,
        analysis_version: 1,
    }
}
fn cost(db: &Connection, n: usize, line: u32, key: &str) -> Result<f64> {
    Ok(db.query_row(
        "SELECT value FROM cost WHERE step=? AND line=? AND metric=?",
        params![n, line, key],
        |r| r.get(0),
    )?)
}

#[test]
fn scheduler_and_heaptrack_use_separate_measurements() -> Result<()> {
    let tmp = tempdir()?;
    let mut lib = Library::open(tmp.path().join("lib"))?;
    let trace = tmp.path().join("f.crt");
    fs::write(
        &trace,
        r#"{"name":"work","kind":"test"}
--- crabbit initial ---
llvm.func @work:
{
  ^entry():
    llvm.call !0
}
!0 = [id = ll.op_id 7]
--- crabbit llvm-to-aarch64-isel ---
aarch64.func external @work
{
  ^entry():
    aarch64.call !0
}
!0 = [origin = ll.derived_from 7]
--- crabbit aarch64-encode ---
aarch64.func external @work
{
  ^entry():
    aarch64.call !0
}
!0 = [origin = ll.derived_from 7]
"#,
    )?;
    let build = lib.load(&trace)?;
    assert_eq!(build.steps[1].id, build.steps[2].id);
    let db = database()?;
    let img = test_image();
    let mut w = writer(&db, &img);
    let recording = tmp.path().join("trace.ebpf");
    fs::write(
        &recording,
        "pliron-ebpf 1 monotonic abc\nenter 4 1 2 9\n work+4\n.\nout 5 1 2 1\n work+4\n.\nin 20 1 2 0\n.\nwake 14 1 2 0\n.\nexit 24 1 2 9\n.\nout 26 1 3 1\n.\nin 30 1 3 0\n.\nout 40 1 4 0\n.\nLost 7 events\n",
    )?;
    ebpf::read(&mut w, &recording)?;
    assert_eq!(w.diagnostics["missing_wakeup"], 1);
    assert_eq!(w.diagnostics["incomplete_wait"], 1);
    assert_eq!(w.diagnostics["lost"], 7);
    backward::analyze(&lib, &build, &db, None, &mut run(Collector::Ebpf))?;
    for step in 0..=2 {
        assert_eq!(cost(&db, step, 4, "blocked.ns")?, 9.);
        assert_eq!(cost(&db, step, 4, "runnable.ns")?, 6.);
        assert_eq!(cost(&db, step, 4, "syscall.9.ns")?, 20.);
    }
    let db = database()?;
    let mut w = writer(&db, &img);
    let heap = tmp.path().join("trace.gz");
    let mut gz = flate2::write::GzEncoder::new(File::create(&heap)?, flate2::Compression::fast());
    gz.write_all(
        b"v 10500 3\ns 4 work\ni 1 0 1 0 0\nt 1 0\na 20 1\na 50 1\n+ 0\nc 1\n- 0\nc 2\n+ 1\n",
    )?;
    gz.finish()?;
    heap::read(&mut w, &heap)?;
    backward::analyze(&lib, &build, &db, None, &mut run(Collector::Heaptrack))?;
    for step in 0..=2 {
        assert_eq!(cost(&db, step, 1, "allocated.bytes")?, 112.);
        assert_eq!(cost(&db, step, 1, "peak.live.bytes")?, 80.);
        assert_eq!(cost(&db, step, 1, "allocations")?, 2.);
    }
    assert!(build.profile(0)?.is_empty());
    Ok(())
}

#[test]
fn perf_lifts_by_byte_range_and_conserves_cost_after_fusion() -> Result<()> {
    let tmp = tempdir()?;
    let mut lib = Library::open(tmp.path().join("lib"))?;
    let trace = tmp.path().join("f.crt");
    fs::write(
        &trace,
        r#"{"name":"test","kind":"test"}
--- crabbit initial ---
llvm.func @work:
{
  ^entry():
    llvm.add !0
    llvm.add !1
}
!0 = [id = ll.op_id 7]
!1 = [id = ll.op_id 8]
--- crabbit llvm-gvn ---
llvm.func @work:
{
  ^entry():
    llvm.add !0
}
!0 = [id = ll.op_id 7, many = ll.derived_from_many [7, 8]]
--- crabbit llvm-to-aarch64-isel ---
aarch64.func @work
{
  ^entry():
    aarch64.adr_literal !0
    aarch64.b target=^end !0
  ^end():
    aarch64.ret !1
}
!0 = [origin = ll.derived_from 7]
!1 = [origin = ll.derived_from -3]
--- crabbit aarch64-encode ---
aarch64.func @work
{
  ^entry():
    aarch64.adr_literal !0
    aarch64.b target=^end !0
  ^end():
    aarch64.ret !1
}
!0 = [origin = ll.derived_from 7]
!1 = [origin = ll.derived_from -3]
"#,
    )?;
    let build = lib.load(&trace)?;
    let db = database()?;
    let img = test_image();
    let mut w = writer(&db, &img);
    for (kind, value, off) in [
        ("cycles", 100, 11),
        ("instructions", 60, 4),
        ("cycles", 9, 12),
        ("cycles", 42, 16),
    ] {
        let site = Some(w.site("work", Some(off))?);
        w.event(Event {
            kind,
            value,
            site,
            ..Default::default()
        })?;
    }
    let mut result = run(Collector::Perf);
    backward::analyze(&lib, &build, &db, None, &mut result)?;
    assert_eq!(cost(&db, 3, 4, "cycles")?, 100.);
    assert_eq!(cost(&db, 3, 7, "cycles")?, 9.);
    assert_eq!(cost(&db, 3, 4, "executions")?, 20.);
    assert_eq!(cost(&db, 1, 1, "frame.cycles")?, 9.);
    for line in [4, 5] {
        assert_eq!(cost(&db, 0, line, "cycles")?, 50.);
        assert_eq!(cost(&db, 0, line, "executions")?, 20.);
    }
    assert_eq!(result.diagnostics["unresolved_code_sites"], 1);
    assert_eq!(
        db.query_row(
            "SELECT sum(share) FROM origin WHERE rule='merged'",
            [],
            |r| r.get::<_, f64>(0)
        )?,
        1.
    );
    Ok(())
}

#[test]
fn reopens_independent_runs_and_rejects_invalid_recordings() -> Result<()> {
    let tmp = tempdir()?;
    let mut lib = Library::open(tmp.path().join("lib"))?;
    let trace = tmp.path().join("input.plir");
    let raw = tmp.path().join("input.stat");
    let binary = std::env::current_exe()?;
    fs::write(&trace, "builtin.module @a")?;
    let build = lib.load(&trace)?;
    for n in [12, 14] {
        fs::write(&raw, format!("0.25;{n};;cycles;1000000;100.0;;\n"))?;
        let result = lib.attach(
            &build,
            Import {
                collector: Collector::Stat,
                recording: &raw,
                binary: &binary,
                map: None,
            },
        )?;
        assert_eq!(result.totals["cycles"], n as f64);
        let chart = result.activity("cycles", None, 4)?;
        assert_eq!(chart.start, 250000000);
        assert_eq!(chart.bins[0].total, n as f64);
        assert!(result.activity("cycles", Some((2, 1)), 4).is_err());
        assert_eq!(result.mapped, 0);
        assert!(result.steps.is_empty());
    }
    fs::write(&raw, "pliron-ebpf 1 monotonic incorrect\n")?;
    assert!(
        lib.attach(
            &build,
            Import {
                collector: Collector::Ebpf,
                recording: &raw,
                binary: &binary,
                map: None
            }
        )
        .is_err()
    );
    fs::remove_file(raw)?;
    let root = tmp.path().join("lib");
    assert!(!root.join("ir.pldb").exists());
    let mut lib = Library::open(root)?;
    let loaded = lib.load(&trace)?;
    assert_eq!(loaded.runs.len(), 2);
    assert!(
        loaded
            .runs
            .iter()
            .all(|r| r.dir.join("recording").is_file())
    );
    fs::write(&trace, "builtin.module @b")?;
    assert!(lib.load(&trace)?.runs.is_empty());
    Ok(())
}

#[test]
fn external_index_uses_exact_columns_and_nonuniform_ranges() -> Result<()> {
    use pliron_db::model::{BlockInfo, Model, OpInfo, Pos, RegionInfo};
    let tmp = tempdir()?;
    let path = tmp.path().join("build.pldb");
    let index = pliron_db::Database::open(&path)?;
    let op = |col| OpInfo {
        opid: "test.inst".into(),
        pos: Some(Pos {
            line: 2,
            column: col,
        }),
        parent_block: Some(0),
        ..Default::default()
    };
    let m = Model {
        ops: vec![
            OpInfo {
                opid: "test.func".into(),
                symbol: Some("work".into()),
                pos: Some(Pos { line: 1, column: 1 }),
                regions: vec![0],
                ..Default::default()
            },
            op(1),
            op(12),
        ],
        regions: vec![RegionInfo {
            parent_op: 0,
            blocks: vec![0],
        }],
        blocks: vec![BlockInfo {
            ops: vec![1, 2],
            ..Default::default()
        }],
        ..Default::default()
    };
    index.import_model("test.func @work\ntest.inst; test.inst".as_bytes(), &m)?;
    drop(index);
    let mut lib = Library::open(tmp.path().join("lib"))?;
    let build = lib.load(&path)?;
    let db = database()?;
    let img = test_image();
    let mut w = writer(&db, &img);
    for (off, value) in [(0, 10), (2, 20), (7, 90)] {
        let site = Some(w.site("work", Some(off))?);
        w.event(Event {
            kind: "cycles",
            value,
            site,
            ..Default::default()
        })?;
    }
    let range = |start, end, col| CodeRange {
        symbol: "work".into(),
        start,
        end,
        line: 2,
        column: Some(col),
        instructions: Some(1),
    };
    let mut map = CodeMap {
        binary_sha256: img.sha.clone(),
        compilation_sha256: build.compilation_sha256.clone(),
        steps: vec!["custom".into()],
        ranges: vec![range(0, 2, 1), range(2, 7, 12)],
    };
    let mut result = run(Collector::Perf);
    backward::analyze(&lib, &build, &db, Some(&map), &mut result)?;
    assert_eq!(
        db.prepare("SELECT col,value FROM cost WHERE line=2 ORDER BY col")?
            .query_map([], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, f64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        [(1, 10.), (12, 20.)]
    );
    assert_eq!(result.diagnostics["unresolved_code_sites"], 1);
    map.ranges[1].start = 1;
    assert!(backward::analyze(&lib, &build, &db, Some(&map), &mut result).is_err());
    assert_eq!(file_digest(&path)?, build.compilation_sha256);
    Ok(())
}

mod report;

#[test]
fn linkage_propagates_across_header_edits_only() -> Result<()> {
    let tmp = tempdir()?;
    let mut lib = Library::open(tmp.path().join("lib"))?;
    let trace = tmp.path().join("linkage.crt");
    for (operand, expected) in [("x", true), ("y", false)] {
        fs::write(
            &trace,
            format!(
                r#"{{"name":"work","kind":"test"}}
--- crabbit lower-dialect-mir ---
llvm.func @work:
  []
{{
  ^entry():
    llvm.add x, x
}}
--- crabbit apply-module-linkage ---
llvm.func @work:
  [llvm_function_linkage: llvm.linkage ExternalLinkage]
{{
  ^entry():
    llvm.add x, {operand}
}}
"#
            ),
        )?;
        let build = lib.load(&trace)?;
        let db = database()?;
        db.execute_batch(
            "INSERT INTO site VALUES(1,'work',0,NULL,NULL);
            INSERT INTO event(kind,value,site) VALUES('cycles',42,1)",
        )?;
        let map = CodeMap {
            steps: build.steps.iter().map(|s| s.label.clone()).collect(),
            ranges: vec![CodeRange {
                symbol: "work".into(),
                start: 0,
                end: 4,
                line: 5,
                column: Some(5),
                instructions: Some(1),
            }],
            ..Default::default()
        };
        let mut r = run(Collector::Perf);
        backward::analyze(&lib, &build, &db, Some(&map), &mut r)?;
        assert_eq!(r.steps.contains(&0), expected);
        if expected {
            assert_eq!(cost(&db, 0, 5, "cycles")?, 42.);
            assert_eq!(
                db.query_row(
                    "SELECT rule FROM origin WHERE step=1 AND line=5",
                    [],
                    |row| row.get::<_, String>(0)
                )?,
                "linkage"
            );
        } else {
            assert!(r.stops["work"].contains("apply-module-linkage"));
        }
    }
    Ok(())
}

#[test]
fn cargo_artifact_keeps_host_device_and_recordings_separate() -> Result<()> {
    use pliron_db::{
        artifact::{Compilation, Device, Image as Binary, MachineRange, Pass, Side},
        model::{BlockInfo, Model, OpInfo, Pos, RegionInfo},
    };
    let tmp = tempdir()?;
    let root = tmp.path();
    let dir = root.join("target/test-triple/release/pliron");
    fs::create_dir_all(&dir)?;
    fs::create_dir_all(root.join(".crabbit-traces"))?;
    fs::write(root.join(".crabbit-traces/legacy.plir"), "legacy")?;
    let path = dir.join("app.pldb");
    let write_build = |id: &str| -> Result<()> {
        let stage = dir.join("temporary");
        let db = pliron_db::Database::open(&stage)?;
        let text = b"demo.func @work\n  demo.add";
        let model = Model {
            ops: vec![
                OpInfo {
                    opid: "demo.func".into(),
                    symbol: Some("work".into()),
                    pos: Some(Pos { line: 1, column: 1 }),
                    regions: vec![0],
                    ..Default::default()
                },
                OpInfo {
                    opid: "demo.add".into(),
                    parent_block: Some(0),
                    pos: Some(Pos { line: 2, column: 3 }),
                    ..Default::default()
                },
            ],
            regions: vec![RegionInfo {
                parent_op: 0,
                blocks: vec![0],
            }],
            blocks: vec![BlockInfo {
                ops: vec![1],
                ..Default::default()
            }],
            ..Default::default()
        };
        let snapshot = db.import_model(&text[..], &model)?.0;
        let ptx = db.import_source(&b"ptx"[..])?.0;
        let pass = |side, name: &str| Pass {
            side,
            name: name.into(),
            snapshot,
            sha256: format!("{:x}", Sha256::digest(text)),
        };
        let c = Compilation {
            id: id.into(),
            name: "demo".into(),
            target: "test-triple".into(),
            compiler: "test".into(),
            configuration: Default::default(),
            passes: vec![
                pass(Side::Device, "initial"),
                pass(Side::Host, "encode"),
                pass(Side::Device, "llvm-op-ids"),
            ],
            images: vec![Binary {
                name: "app".into(),
                kind: "Executable".into(),
                sha256: "a".repeat(64),
            }],
            device: Some(Device {
                architecture: "sm_80".into(),
                entries: vec!["work".into()],
                ptx,
                sha256: format!("{:x}", Sha256::digest(b"ptx")),
            }),
        };
        db.finish_compilation(
            &c,
            &BTreeMap::from([(
                "work".into(),
                vec![MachineRange {
                    start: 5,
                    end: 12,
                    instructions: 1,
                    line: 2,
                    column: 3,
                    op: 1,
                }],
            )]),
            Some(b"{}"),
        )?;
        drop(db);
        fs::rename(stage, &path)?;
        Ok(())
    };
    write_build("first")?;
    let mut lib = Library::open(root.join("library"))?;
    lib.discover(root)?;
    assert_eq!(lib.versions.len(), 2);
    assert!(lib.versions.iter().any(|v| v.source == path));
    let build = lib.load(&path)?;
    assert_eq!(build.steps.len(), 4);
    assert!(!root.join("library").exists());
    assert_eq!(build.steps[0].label, "encode");
    assert_eq!(build.analysis_step(), 0);
    assert_eq!(build.previous_step(1), None);
    assert_eq!(build.previous_step(2), Some(1));
    assert_eq!(build.previous_step(3), None);
    let db = database()?;
    let img = test_image();
    let mut writer = writer(&db, &img);
    let site = Some(writer.site("work", Some(9))?);
    writer.event(Event {
        site,
        kind: "cycles",
        value: 23,
        ..Default::default()
    })?;
    let mut result = run(Collector::Perf);
    backward::analyze(&lib, &build, &db, None, &mut result)?;
    assert_eq!(result.steps, [0]);
    assert_eq!(
        db.query_row(
            "SELECT value FROM cost WHERE step=0 AND line=2 AND col=3",
            [],
            |r| r.get::<_, f64>(0)
        )?,
        23.
    );
    let binary = std::env::current_exe()?;
    let err = lib
        .attach(
            &build,
            Import {
                binary: &binary,
                recording: &path,
                map: None,
                collector: Collector::Stat,
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("SHA-256"));
    write_build("second")?;
    let second = lib.load(&path)?;
    assert_ne!(second.runs_dir, build.runs_dir);
    assert_eq!(build.artifact.as_ref().unwrap().compilation.id, "first");
    assert_eq!(second.artifact.as_ref().unwrap().compilation.id, "second");
    assert!(!root.join("library").exists());
    assert_eq!(lib.versions.iter().filter(|v| v.source == path).count(), 1);
    Ok(())
}
