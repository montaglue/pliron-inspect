//! NVIDIA Nsight Compute. A launch is a profiler result, not a timestamp.
//! Retain counters verbatim. Only additive metrics become profile weights.
mod mapping;
mod source;
mod summary;
pub use summary::{Counter, Gpu, Instruction, Launch, Origin};

use super::*;
use csv::StringRecord;
use std::io::{BufRead, Seek, Write};
use std::process::Command;

const TABLES:&str="
CREATE TABLE gpu_launch(id INTEGER PRIMARY KEY,report_id TEXT,kernel TEXT,pid INTEGER,
   context TEXT,stream TEXT,grid TEXT,block TEXT,device TEXT,duration_ns REAL,site INTEGER);
CREATE TABLE gpu_counter(launch INTEGER,name TEXT,unit TEXT,raw TEXT,PRIMARY KEY(launch,name)) WITHOUT ROWID;
CREATE TABLE gpu_pc(launch INTEGER,offset INTEGER,pc INTEGER,sass TEXT,ptx_line INTEGER,site INTEGER,
   PRIMARY KEY(launch,offset)) WITHOUT ROWID;
CREATE TABLE gpu_value(launch INTEGER,offset INTEGER,metric TEXT,value INTEGER,
   PRIMARY KEY(launch,offset,metric)) WITHOUT ROWID;
CREATE TABLE gpu_origin(kernel TEXT,ptx_line INTEGER,op TEXT,share REAL,line INTEGER,col INTEGER,
   PRIMARY KEY(kernel,ptx_line,op)) WITHOUT ROWID;
";

fn page(report: &Path, args: &[&str]) -> Result<File> {
    // The SASS and raw pages can be much larger than the binary report.
    // Keep the output on disk and require a successful export before parsing.
    let mut file = tempfile::tempfile()?;
    let output = Command::new("ncu")
        .env("LC_ALL", "C")
        .args(["--config-file", "off", "--import"])
        .arg(report)
        .args([
            "--csv",
            "--print-units",
            "base",
            "--print-kernel-base",
            "mangled",
        ])
        .args(args)
        .stdout(file.try_clone()?)
        .output()
        .context("run ncu to export the Nsight report, or import a raw-page CSV")?;
    file.rewind()?;
    if !output.status.success() {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::Read::take(&mut file, 2048), &mut text)?;
        anyhow::bail!(
            "ncu export {args:?} failed: {text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(file)
}

fn records(input: impl io::Read) -> csv::StringRecordsIntoIter<impl io::Read> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(input)
        .into_records()
}

fn column(row: &StringRecord, k: &str) -> Option<usize> {
    row.iter().position(|s| s == k)
}

fn duration(value: &str, unit: &str) -> Option<f64> {
    let scale = match unit {
        "ns" | "nsecond" => 1.,
        "us" | "µs" | "usecond" => 1e3,
        "ms" | "msecond" => 1e6,
        "s" | "second" => 1e9,
        _ => return None,
    };
    let ns = value.replace(',', "").parse::<f64>().ok()? * scale;
    (ns.is_finite() && ns >= 0.).then_some(ns)
}

fn raw(db: &Connection, input: impl io::Read) -> Result<usize> {
    let mut rows = records(input);
    let mut head = StringRecord::new();
    let mut units = StringRecord::new();
    let mut id = 0usize;
    let mut insert = db.prepare("INSERT INTO gpu_counter VALUES(?,?,?,?)")?;
    while let Some(row) = rows.next() {
        let row = row?;
        if row.is_empty() || row[0].starts_with("==") {
            continue;
        }
        if column(&row, "Kernel Name").is_some() && column(&row, "ID").is_some() {
            head = row;
            units = rows.next().context("missing Nsight units row")??;
            ensure!(
                head.len() == units.len()
                    && units[column(&head, "Kernel Name").unwrap()].is_empty(),
                "expected --page raw CSV with a units row"
            );
            continue;
        }
        ensure!(
            !head.is_empty() && row.len() == head.len(),
            "expected ncu --page raw --csv, found {} columns",
            row.len()
        );
        let field = |key| column(&head, key).map_or("", |i| &row[i]);
        let kernel = field("Kernel Name");
        ensure!(
            !kernel.is_empty() && !field("ID").is_empty(),
            "missing Nsight launch ID or kernel name"
        );
        id += 1;
        let ns = column(&head, "gpu__time_duration.sum").and_then(|i| duration(&row[i], &units[i]));
        db.execute(
            "INSERT INTO gpu_launch VALUES(?,?,?,?,?,?,?,?,?,?,NULL)",
            params![
                id,
                field("ID"),
                kernel,
                field("Process ID").parse::<i32>().ok(),
                field("Context"),
                field("Stream"),
                field("Grid Size"),
                field("Block Size"),
                field("Device"),
                ns
            ],
        )?;
        for ((name, unit), raw) in head.iter().zip(units.iter()).zip(row.iter()) {
            if !name.is_empty()
                && !raw.is_empty()
                && !matches!(
                    name,
                    "Kernel Name"
                        | "ID"
                        | "Process ID"
                        | "Context"
                        | "Stream"
                        | "Grid Size"
                        | "Block Size"
                        | "Device"
                )
            {
                insert.execute(params![id, name, unit, raw])?;
            }
        }
    }
    ensure!(id > 0, "no kernel launches in the Nsight raw page");
    Ok(id)
}

pub(super) fn read(
    lib: &Library,
    build: &Build,
    w: &mut Writer<'_>,
    recording: &Path,
    binary: &Path,
    map: Option<&Path>,
) -> Result<Option<usize>> {
    let db = w.db;
    db.execute_batch(TABLES)?;
    let mut file = BufReader::new(File::open(recording)?);
    let native = file.fill_buf()?.starts_with(b"NVR\0");
    if native {
        raw(db, page(recording, &["--page", "raw"])?)?;
        let sass = page(recording, &["--page", "source", "--print-source", "sass"])?;
        source::parse(w, sass)?;
    } else {
        ensure!(
            map.is_none(),
            "a PTX line map requires a .ncu-rep with SASS observations"
        );
        raw(db, file)?;
        w.note("nsight_raw_csv_without_source", 1);
    }
    let step = mapping::bind(lib, build, w, binary, native.then_some(recording), map)?;
    ensure!(
        file_digest(binary)? == w.image.sha,
        "GPU image changed during import"
    );
    publish(w, step)
}

fn publish(w: &mut Writer<'_>, step: usize) -> Result<Option<usize>> {
    let db = w.db;
    db.execute_batch("
        INSERT INTO event(pid,kind,value,site)
            SELECT pid,'gpu.launches',1,site FROM gpu_launch;
        INSERT INTO event(pid,kind,value,site)
            SELECT pid,'gpu.duration.ns',duration_ns,site FROM gpu_launch WHERE duration_ns IS NOT NULL;
        INSERT INTO event(pid,kind,value,ip,site)
            SELECT l.pid,v.metric,v.value,p.pc,p.site
            FROM gpu_value v JOIN gpu_pc p USING(launch,offset) JOIN gpu_launch l ON l.id=p.launch;
    ")?;
    db.execute(
        "INSERT INTO cost SELECT ?,s.line,s.col,e.kind,total(e.value)
        FROM event e JOIN site s ON s.id=e.site WHERE s.line IS NOT NULL
        GROUP BY s.line,s.col,e.kind",
        [step],
    )?;
    // Multi-parent line maps may give several weighted destinations to
    // one PC observation. Never duplicate the original sample in event.
    db.execute(
        "INSERT INTO cost SELECT ?,o.line,o.col,v.metric,total(v.value*o.share)
        FROM gpu_value v JOIN gpu_pc p USING(launch,offset) JOIN gpu_launch l ON l.id=p.launch
        JOIN gpu_origin o ON o.kernel=l.kernel AND o.ptx_line=p.ptx_line
        WHERE p.site IS NULL AND o.line IS NOT NULL GROUP BY o.line,o.col,v.metric
        ON CONFLICT(step,line,col,metric) DO UPDATE SET value=cost.value+excluded.value",
        [step],
    )?;
    let mapped: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM cost)", [], |r| r.get(0))?;
    if !mapped {
        w.note("nsight_no_ir_match", 1);
    }
    Ok(mapped.then_some(step))
}

impl Run {
    /// One JSON object per recorded counter. Keep the original precision,
    /// spelling, text-valued attributes and units of the raw page.
    pub fn write_counters(
        &self,
        launch: Option<usize>,
        filter: &str,
        mut out: impl Write,
    ) -> Result<()> {
        ensure!(
            matches!(self.collector, Collector::Nsight),
            "select an Nsight Compute run"
        );
        let db = self.open()?;
        if let Some(n) = launch {
            ensure!(
                db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM gpu_launch WHERE id=?)",
                    [n],
                    |r| r.get::<_, bool>(0)
                )?,
                "unknown launch {n}"
            );
        }
        let mut q=db.prepare("SELECT launch,kernel,name,unit,raw FROM gpu_counter c JOIN gpu_launch l ON c.launch=l.id
            WHERE (?1 IS NULL OR c.launch=?1) AND instr(name,?2)>0 ORDER BY launch,name")?;
        let mut rows = q.query(params![launch, filter])?;
        while let Some(row) = rows.next()? {
            let val = serde_json::json!({"launch":row.get::<_,usize>(0)?,"kernel":row.get::<_,String>(1)?,
                "name":row.get::<_,String>(2)?,"unit":row.get::<_,String>(3)?,"value":row.get::<_,String>(4)?});
            serde_json::to_writer(&mut out, &val)?;
            writeln!(out)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tempfile::tempdir;

    const CSV: &str = r#""ID","Process ID","Kernel Name","Grid Size","gpu__time_duration.sum","occupancy","description"
"","","","","us","%",""
"0","23","add","(4, 1, 1)","1.25","65.23","a, b"
"1","23","add","(2, 1, 1)","2.5","75.23","N/A"
"#;

    #[test]
    fn portable_raw_counters_keep_launch_units_and_scope() -> Result<()> {
        let tmp = tempdir()?;
        let path = tmp.path().join("f.plir");
        let csv = tmp.path().join("report.csv");
        fs::write(&path, "llvm.func @add:\n{\n  ^entry():\n    llvm.ret\n}\n")?;
        fs::write(&csv, CSV)?;
        let mut lib = Library::open(tmp.path().join("lib"))?;
        let build = lib.load(&path)?;
        let binary = std::env::current_exe()?;
        let run = lib.attach(
            &build,
            Import {
                collector: Collector::Nsight,
                recording: &csv,
                binary: &binary,
                map: None,
            },
        )?;
        assert_eq!(run.totals["gpu.launches"], 2.);
        assert_eq!(run.totals["gpu.duration.ns"], 3750.);
        assert_eq!(run.totals.len(), 2);
        assert_eq!(run.timeline, None);
        assert_eq!(run.steps, [0]);
        assert_eq!(run.profile(0)?[&1]["gpu.duration.ns"], 3750.);
        let mut buffer = Vec::new();
        run.write_counters(Some(1), "occupancy", &mut buffer)?;
        let output: serde_json::Value = serde_json::from_slice(&buffer)?;
        assert_eq!(output["value"], "65.23");
        assert_eq!(output["unit"], "%");
        assert!(run.write_counters(Some(3), "", io::sink()).is_err());
        let build = lib.load(&path)?;
        let gpu = lib
            .analyze(&build, 0, 1)?
            .runtime
            .unwrap()
            .evidence
            .gpu
            .unwrap();
        assert_eq!(gpu.launch_count, 2);
        assert_eq!(gpu.launches.len(), 1);
        assert_eq!(gpu.launches[0].launch, 2);
        assert_eq!(gpu.launches[0].grid, "(2, 1, 1)");
        assert_eq!(gpu.launches[0].duration_ns, Some(2500.));
        assert!(gpu.instructions.is_empty());
        fs::write(&csv, "ID,Kernel Name\n0,hello\n")?;
        assert!(
            lib.attach(
                &build,
                Import {
                    collector: Collector::Nsight,
                    recording: &csv,
                    binary: &binary,
                    map: None
                }
            )
            .is_err()
        );
        assert_eq!(lib.load(&path)?.runs.len(), 1);
        Ok(())
    }

    const SECTION: &str = r##""Kernel Name","add",
"Address","Source","Warp Stall Sampling (All Samples)","# Samples","stall_long_sb","stall_long_sb (Not Issued)","Instructions Executed"
"0x1000","  MOV R0, R1","5","5","4","1","1,000"
"0x1010","  EXIT","1","1","0","0","32"
"##;

    fn example(f: impl FnOnce(&mut Writer<'_>) -> Result<()>) -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        db.execute_batch(TABLES)?;
        raw(&db, CSV.as_bytes())?;
        let image = Image {
            sha: String::new(),
            id: vec![],
            symbols: Default::default(),
        };
        let mut w = Writer {
            image: &image,
            db: &db,
            diagnostics: Default::default(),
            sites: Default::default(),
        };
        f(&mut w)
    }

    #[test]
    fn duplicate_sass_exports_keep_separate_launches_and_no_double_counting() -> Result<()> {
        example(|w| {
            source::parse(w, Cursor::new(SECTION.repeat(4)))?;
            let g = Gpu::read(w.db, None, "gpu.samples", 8)?;
            assert_eq!(g.instructions.len(), 4);
            assert_eq!(g.weight, 12.);
            assert_eq!(g.with_ptx, 0.);
            assert_eq!(g.stalls["gpu.stall.long_sb"], 8.);
            assert_eq!(g.stalls.len(), 1);
            assert_eq!(g.instructions[1].launch, 2);
            assert_eq!(g.instructions[2].offset, 16);
            assert_eq!(Gpu::read(w.db, None, "gpu.instructions", 2)?.weight, 2064.);
            Ok(())
        })
    }

    #[test]
    fn ambiguous_source_order_leaves_counters_intact() -> Result<()> {
        example(|w| {
            let other = SECTION.replace("add", "another");
            source::parse(w, Cursor::new(format!("{SECTION}{other}")))?;
            assert_eq!(w.diagnostics["nsight_ambiguous_sass_sections"], 1);
            let g = Gpu::read(w.db, None, "gpu.samples", 2)?;
            assert_eq!(g.launch_count, 2);
            assert!(g.instructions.is_empty());
            Ok(())
        })
    }
}
