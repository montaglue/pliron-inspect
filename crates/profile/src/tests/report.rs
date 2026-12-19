use super::*;

fn example(root: &Path) -> Result<(Library, Build)> {
    let mut lib = Library::open(root.join("library"))?;
    let trace = root.join("two.crt");
    fs::write(
        &trace,
        r#"{"name":"work","kind":"test"}
--- crabbit initial ---
llvm.func @work:
{
  ^entry():
    llvm.add
    llvm.load
}
--- crabbit optimize ---
llvm.func @work:
{
  ^entry():
    llvm.add
}
"#,
    )?;
    let build = lib.load(&trace)?;
    Ok((lib, build))
}

fn recording(root: &Path, build: &mut Build, collector: Collector, sql: &str) -> Result<()> {
    let mut r = run(collector);
    r.dir = root.join(format!("run-{}", build.runs.len()));
    fs::create_dir(&r.dir)?;
    r.steps = vec![0, 1];
    r.compilation_sha256 = build.compilation_sha256.clone();
    let db = Connection::open(r.dir.join("profile.sqlite"))?;
    db.execute_batch(SCHEMA)?;
    db.execute_batch(sql)?;
    build.runs.push(r);
    Ok(())
}

#[test]
fn source_only_compares_passes_without_a_profile() -> Result<()> {
    let tmp = tempdir()?;
    let (lib, b) = example(tmp.path())?;
    let first = lib.analyze(&b, 0, 3)?;
    assert!(first.runtime.is_none() && first.previous.is_none());
    assert_eq!(first.structure.after.operations, 2);
    assert_eq!(first.structure.after.blocks, 1);
    assert!(!first.structure.after.indexed);
    let delta = lib.analyze(&b, 1, 3)?.structure;
    assert_eq!(delta.functions[0].name, "work");
    assert_eq!(delta.functions[0].after, 1);
    assert_eq!(delta.opcodes.len(), 1);
    let removed = &delta.opcodes[0];
    assert_eq!(removed.name, "llvm.load");
    assert_eq!((removed.before, removed.after), (Some(1), 0));
    assert_eq!((removed.previous_line, removed.line), (Some(5), None));
    assert!(lib.analyze(&b, 2, 1).is_err());
    assert!(lib.analyze(&b, 0, 0).is_err());
    assert!(lib.analyze(&b, 0, 101).is_err());
    Ok(())
}

#[test]
fn attribution_conserves_cycles_and_matches_only_same_positions_and_binary() -> Result<()> {
    let tmp = tempdir()?;
    let (lib, mut b) = example(tmp.path())?;
    recording(
        tmp.path(),
        &mut b,
        Collector::Perf,
        "
       CREATE TABLE memory(event,weight,data_src,phys_addr);
       CREATE TABLE branch(event,ordinal,source,target,flags);
       INSERT INTO site VALUES(1,'work',0,4,5);
       INSERT INTO event(kind,value,site) VALUES('cycles',100,1),('cycles',12,NULL);
       INSERT INTO branch VALUES(1,0,16,32,0);
       INSERT INTO cost VALUES(1,4,5,'cycles',100),(0,4,5,'regalloc.cycles',50),
          (0,5,5,'regalloc.cycles',50),(0,4,5,'cycles',0),
          (0,4,5,'executions',20),(0,5,5,'executions',20);
       INSERT INTO origin VALUES(1,4,5,4,5,'regalloc',0.5),(1,4,5,5,5,'regalloc',0.5);",
    )?;
    b.select_run(Some(0));
    b.metric = "cycles".into();
    let r = lib.analyze(&b, 0, 5)?.runtime.unwrap();
    assert_eq!(r.costs[0].total, Some(100.));
    assert_eq!(r.costs[1].total, r.costs[0].total);
    assert_eq!(r.costs[0].positions, 2);
    assert_eq!(r.decisions.len(), 1);
    assert_eq!(
        (r.decisions[0].cycles, r.decisions[0].owner_cycles),
        (100., 50.)
    );
    assert_eq!(r.hotspots[0].source, "llvm.add");
    assert_eq!(r.hotspots[0].value, 50.);
    assert_eq!(r.evidence.branches[0].source_line, None);
    assert_eq!(r.evidence.events[0].mapped, 1);
    assert_eq!(r.evidence.events[0].mapped_value, 100.);
    assert_eq!(r.evidence.events[0].total, 112.);
    assert!(r.evidence.functions[0].other_runs.is_empty());
    for _ in 0..3 {
        recording(
            tmp.path(),
            &mut b,
            Collector::Ebpf,
            "
           INSERT INTO site VALUES(1,'work',NULL,1,1);
           INSERT INTO event(kind,value,site) VALUES('blocked.ns',20,1);
           INSERT INTO cost VALUES(0,4,5,'blocked.ns',9),(0,4,6,'blocked.ns',11);",
        )?;
    }
    b.runs[2].binary_sha256 = "different".into();
    b.runs[3].compilation_sha256 = "different".into();
    let r = lib.analyze(&b, 0, 5)?.runtime.unwrap();
    let related = &r.hotspots[0].other_runs;
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].run, 2);
    assert_eq!(related[0].metrics["blocked.ns"], 9.);
    assert!(r.hotspots[1].other_runs.is_empty());
    let by_fn = &r.evidence.functions[0].other_runs;
    assert_eq!(by_fn.len(), 1);
    assert_eq!(by_fn[0].metrics["blocked.ns"], 20.);
    b.metric = "executions".into();
    let r = lib.analyze(&b, 0, 1)?.runtime.unwrap();
    assert_eq!(r.costs[0].total, None);
    assert_eq!(r.hotspots.len(), 1);
    assert!(r.decisions.is_empty());
    Ok(())
}

#[test]
fn ebpf_durations_stack_and_thread_totals_are_scoped_to_one_event_kind() -> Result<()> {
    let tmp = tempdir()?;
    let (lib, mut b) = example(tmp.path())?;
    recording(
        tmp.path(),
        &mut b,
        Collector::Ebpf,
        "
        INSERT INTO site VALUES(1,'work',4,4,5);
        INSERT INTO stack VALUES(1,'work');
        WITH RECURSIVE times(t) AS (VALUES(1) UNION ALL SELECT t+1 FROM times WHERE t<100)
        INSERT INTO event(pid,tid,kind,value,site,stack)
            SELECT 11,22,'blocked.ns',t,1,1 FROM times;
        INSERT INTO event(pid,tid,kind,value) VALUES(11,22,'runnable.ns',9999);",
    )?;
    b.runs[0].diagnostics.insert("incomplete_wait".into(), 2);
    b.select_run(Some(0));
    b.metric = "blocked.ns".into();
    let r = lib.analyze(&b, 1, 3)?.runtime.unwrap();
    assert_eq!(r.diagnostics["incomplete_wait"], 2);
    let e = r.evidence;
    let d = e.durations.unwrap();
    assert_eq!((d.p50, d.p95, d.p99), (50, 95, 99));
    assert_eq!(e.stacks[0].value, 5050.);
    assert_eq!(e.threads[0].longest, 100.);
    assert_eq!(e.threads[0].count, 100);
    assert_eq!(e.functions[0].hottest_line, Some(4));
    assert_eq!(e.events.len(), 2);
    Ok(())
}

#[test]
fn heap_sites_use_the_same_peak_even_when_timestamps_tie() -> Result<()> {
    let tmp = tempdir()?;
    let (lib, mut b) = example(tmp.path())?;
    recording(
        tmp.path(),
        &mut b,
        Collector::Heaptrack,
        "
        INSERT INTO site VALUES(1,'old',NULL,NULL,NULL),(2,'work',NULL,1,1);
        INSERT INTO event(kind,value,time_ns,site) VALUES
            ('allocated.bytes',60,1,1),('freed.bytes',60,1,1),
            ('allocated.bytes',90,1,2),('freed.bytes',90,1,2),
            ('allocated.bytes',40,1,1);
        INSERT INTO metadata VALUES('peak.row',3),('peak.bytes',90),('live.bytes',40);",
    )?;
    b.select_run(Some(0));
    b.metric = "allocated.bytes".into();
    let heap = lib
        .analyze(&b, 0, 3)?
        .runtime
        .unwrap()
        .evidence
        .heap
        .unwrap();
    assert_eq!(heap.peak_time_ns, Some(1));
    assert_eq!((heap.allocations, heap.allocated_bytes), (3, 190));
    assert_eq!(heap.sites[0].peak_live_bytes, 90);
    assert_eq!(heap.sites[1].peak_live_bytes, 0);
    assert_eq!(heap.sites[1].final_live_bytes, 40);
    Ok(())
}

#[test]
fn branch_edges_keep_unknown_predictions_and_raw_memory_sources() -> Result<()> {
    let tmp = tempdir()?;
    let (lib, mut b) = example(tmp.path())?;
    recording(tmp.path(),&mut b,Collector::Perf,"
        CREATE TABLE memory(event,weight,data_src,phys_addr);
        CREATE TABLE branch(event,ordinal,source,target,flags,source_site,target_site);
        INSERT INTO site VALUES(1,'work',0,4,5);
        INSERT INTO event(kind,value,site,pid,addr) VALUES('cycles',40,1,12,48),('cycles',30,1,12,48);
        INSERT INTO branch VALUES(1,0,16,32,1,1,NULL),(1,1,16,32,0,1,NULL),(2,0,16,32,2,1,NULL);
        INSERT INTO memory VALUES(1,0,-1,NULL),(2,0,-1,NULL);")?;
    b.select_run(Some(0));
    b.metric = "cycles".into();
    let e = lib.analyze(&b, 1, 3)?.runtime.unwrap().evidence;
    let edge = &e.branches[0];
    assert_eq!(
        (edge.observations, edge.mispredicted, edge.predicted),
        (3, 1, 1)
    );
    assert_eq!((edge.source_line, edge.target_line), (Some(4), None));
    let memory = &e.memory[0];
    assert_eq!((memory.samples, memory.addresses), (2, 1));
    assert_eq!(memory.data_source.as_deref(), Some("0xffffffffffffffff"));
    Ok(())
}

#[test]
fn indexed_structure_uses_region_and_block_edges() -> Result<()> {
    use pliron_db::model::{BlockInfo, Model, OpInfo, Pos, RegionInfo};
    let tmp = tempdir()?;
    let (lib, b) = example(tmp.path())?;
    let model = Model {
        ops: vec![
            OpInfo {
                opid: "llvm.func".into(),
                symbol: Some("work".into()),
                regions: vec![0],
                pos: Some(Pos { line: 1, column: 1 }),
                ..Default::default()
            },
            OpInfo {
                opid: "llvm.add".into(),
                parent_block: Some(0),
                pos: Some(Pos { line: 4, column: 5 }),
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
    let path = tmp.path().join("model.json");
    fs::write(&path, serde_json::to_vec(&model)?)?;
    lib.index(&b, lib.snapshot(&b, 1)?.id(), File::open(path)?)?;
    let s = lib.analyze(&b, 1, 5)?.structure;
    assert!(s.after.indexed && !s.before.unwrap().indexed);
    assert_eq!(
        (s.after.functions, s.after.blocks, s.after.operations),
        (1, 1, 1)
    );
    assert_eq!(s.functions[0].line, Some(1));
    assert_eq!(s.opcodes[0].name, "llvm.load");
    Ok(())
}
