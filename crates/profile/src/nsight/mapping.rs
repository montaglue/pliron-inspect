//! Correlate the SASS in a report with the exact PTX carried in a line-info
//! cubin. PTX line numbers and LLVM operation IDs live in separate namespaces.
use super::*;
use pliron_db::Snapshot;
use std::collections::{BTreeSet, HashSet};

#[derive(Deserialize)]
struct Entry {
    start: u32,
    end: u32,
    lines: BTreeMap<u32, Tag>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Tag {
    Root(String),
    Ops(Vec<i64>),
}

type Position = (u32, u32);
type Lines = BTreeMap<u64, (u32, String)>;
type Layout = HashMap<String, Lines>;

fn opcode(text: &str) -> Option<&str> {
    text.split_whitespace()
        .find(|s| !s.starts_with('@'))
        .map(|s| s.trim_end_matches(';'))
}

fn disassembly(reader: impl BufRead) -> Result<Layout> {
    let mut result = Layout::new();
    let mut kernel = None;
    let mut line = None;
    for row in reader.lines() {
        let row = row?;
        let text = row.trim();
        if let Some(section) = text.strip_prefix(".section") {
            kernel = section
                .trim()
                .strip_prefix(".text.")
                .and_then(|s| s.split_once(','))
                .map(|(s, _)| s.to_owned());
            line = None;
        } else if text.starts_with("//## File ") {
            line = text
                .strip_prefix("//## File \".nv_debug_ptx_txt\", line ")
                .and_then(|n| n.split_whitespace().next())
                .and_then(|n| n.parse::<u32>().ok())
                .filter(|n| *n > 0);
        } else if let (Some(kernel), Some(line), Some((offset, instruction))) = (
            &kernel,
            line,
            text.strip_prefix("/*").and_then(|s| s.split_once("*/")),
        ) {
            let offset = u64::from_str_radix(offset, 16)?;
            if let Some(op) = opcode(instruction) {
                let old = result
                    .entry(kernel.clone())
                    .or_default()
                    .insert(offset, (line, op.to_owned()));
                ensure!(old.is_none(), "repeated SASS offset in {kernel}");
            }
        }
    }
    Ok(result)
}

fn layout(cubin: &Path) -> Result<Layout> {
    let mut file = tempfile::tempfile()?;
    let result = Command::new("nvdisasm")
        .args(["-gp", "-c"])
        .arg(cubin.canonicalize()?)
        .stdout(file.try_clone()?)
        .output()
        .context("run nvdisasm to map cubin instructions to PTX")?;
    ensure!(
        result.status.success(),
        "nvdisasm failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    file.rewind()?;
    disassembly(BufReader::new(file))
}

fn verify_ptx(input: impl io::Read, ptx: &[&str]) -> Result<()> {
    let mut seen = 0usize;
    for row in records(input) {
        let row = row?;
        let Some(n) = row.get(0).and_then(|s| s.parse::<usize>().ok()) else {
            continue;
        };
        if n == 1 && seen == ptx.len() {
            seen = 0;
        }
        ensure!(
            n == seen + 1 && row.get(1).map(str::trim) == ptx.get(seen).copied(),
            "Nsight report and cubin have different PTX at line {n}"
        );
        seen = n;
    }
    ensure!(
        seen == ptx.len() && seen > 0,
        "Nsight report has no matching embedded PTX"
    );
    Ok(())
}

fn entries(ptx: &[&str]) -> HashMap<String, u32> {
    let mut entries = HashMap::new();
    for (i, s) in ptx.iter().enumerate() {
        let mut words = s.split_whitespace();
        if words.any(|w| w == ".entry")
            && let Some(name) = words.next()
        {
            entries.insert(name.split('(').next().unwrap().to_owned(), (i + 1) as u32);
        }
    }
    entries
}

fn site(w: &mut Writer<'_>, name: &str, offset: Option<u64>, pos: Position) -> Result<i64> {
    let id = w.site(name, offset)?;
    w.db.execute(
        "UPDATE site SET line=?,col=? WHERE id=?",
        params![pos.0, pos.1, id],
    )?;
    Ok(id)
}

fn origins(
    db: &Connection,
    kernel: &str,
    entry: &Entry,
    ids: &HashMap<i64, Position>,
) -> Result<HashMap<u32, Position>> {
    let mut stmt = db.prepare("INSERT INTO gpu_origin VALUES(?,?,?,?,?,?)")?;
    let mut unique = HashMap::new();
    for (&line, tag) in &entry.lines {
        ensure!(
            (entry.start..=entry.end).contains(&line),
            "line {line} outside PTX entry {kernel}"
        );
        match tag {
            Tag::Root(root) => {
                ensure!(root.starts_with("ptx:"), "invalid synthetic PTX origin");
                stmt.execute(params![kernel, line, root, 1., None::<u32>, None::<u32>])?;
            }
            Tag::Ops(ops) => {
                let parents = ops.iter().copied().collect::<BTreeSet<_>>();
                ensure!(
                    !parents.is_empty() && parents.len() == ops.len(),
                    "empty or repeated PTX origin at line {line}"
                );
                for id in parents {
                    let pos = ids.get(&id).copied();
                    stmt.execute(params![
                        kernel,
                        line,
                        id.to_string(),
                        1. / ops.len() as f64,
                        pos.map(|p| p.0),
                        pos.map(|p| p.1)
                    ])?;
                    if ops.len() == 1
                        && let Some(p) = pos
                    {
                        unique.insert(line, p);
                    }
                }
            }
        }
    }
    Ok(unique)
}

fn direct_ptx(snapshot: &Snapshot, ptx: &[&str]) -> Result<bool> {
    let n = snapshot.summary().lines as usize;
    if n != ptx.len() && n != ptx.len() + 1 {
        return Ok(false);
    }
    for (i, s) in ptx.iter().enumerate() {
        if snapshot.line((i + 1) as u32)?.trim() != *s {
            return Ok(false);
        }
    }
    Ok(n == ptx.len() || snapshot.line(n as u32)?.trim().is_empty())
}

pub(super) fn bind(
    lib: &Library,
    build: &Build,
    w: &mut Writer<'_>,
    binary: &Path,
    report: Option<&Path>,
    map: Option<&Path>,
) -> Result<usize> {
    let db = w.db;
    let names = db
        .prepare("SELECT DISTINCT kernel FROM gpu_launch")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    let mut map: Option<HashMap<String, Entry>> = map
        .map(|p| -> Result<_> { Ok(serde_json::from_reader(BufReader::new(File::open(p)?))?) })
        .transpose()?;
    let start = if build.artifact.is_some() {
        build.host_len()
    } else {
        0
    };
    let numbered = (start..build.steps.len()).find(|&i| build.steps[i].label == "llvm-op-ids");
    let step = numbered.unwrap_or(build.steps.len() - 1);
    let snapshot = lib.snapshot(build, step)?;
    let mut layout = Layout::new();
    let mut headers = HashMap::new();
    let mut direct = false;
    if let Some(report) = report
        && (map.is_some() || binary.extension().is_some_and(|s| s == "cubin"))
    {
        let bytes = fs::read(binary)?;
        let obj = object::File::parse(&*bytes)?;
        if let Some(section) = obj.section_by_name(".nv_debug_ptx_txt") {
            let text = std::str::from_utf8(section.data()?)?;
            let ptx: Vec<_> = text.split_terminator('\0').map(str::trim).collect();
            if let Some(step) = build.ptx_step() {
                ensure!(
                    direct_ptx(&lib.snapshot(build, step)?, &ptx)?,
                    "compilation PTX differs from the recorded cubin"
                );
                if map.is_none()
                    && numbered.is_some()
                    && let Some(bytes) = build.artifact.as_ref().unwrap().ptx_map()?
                {
                    map = Some(serde_json::from_slice(&bytes)?);
                }
            }
            let exported = page(report, &["--page", "source", "--print-source", "ptx"])?;
            verify_ptx(exported, &ptx)?;
            headers = entries(&ptx);
            ensure!(
                names.iter().any(|n| headers.contains_key(n)),
                "no recorded kernel belongs to this cubin"
            );
            if let Some(map) = &map {
                ensure!(
                    names.iter().any(|n| map.contains_key(n)),
                    "line map has no matching kernel"
                );
                for (name, e) in map {
                    ensure!(
                        headers.get(name) == Some(&e.start)
                            && e.start <= e.end
                            && e.end as usize <= ptx.len(),
                        "line map does not match PTX entry {name}"
                    );
                }
            }
            direct = direct_ptx(&snapshot, &ptx)?;
            if build.source.extension().is_some_and(|s| s == "ptx") {
                ensure!(direct, "selected PTX differs from the recorded cubin");
            }
            layout = self::layout(binary)?;
            for (kernel, lines) in &layout {
                for (line, _) in lines.values() {
                    ensure!(
                        *line as usize <= ptx.len(),
                        "PTX line outside module for {kernel}"
                    );
                }
            }
        } else {
            w.note("nsight_missing_ptx_line_info", 1);
        }
    }
    ensure!(
        map.is_none() || !layout.is_empty(),
        "a PTX line map requires the matching cubin built with line info"
    );
    if layout.is_empty() && report.is_some() {
        w.note("nsight_no_ptx_mapping", 1);
    }
    let functions = if direct {
        HashMap::new()
    } else {
        ir::read(&snapshot, &names)?
    };
    for name in names {
        let mut ids = HashMap::new();
        let mut head = None;
        if direct {
            head = headers.get(&name).map(|&n| (n, 1));
        } else if let Some(f) = functions.get(&name) {
            head = Some((f.ops[0].line, f.ops[0].col));
            if map.is_some()
                && (numbered.is_some() || build.steps.len() == 1)
                && f.ops[0].name == "llvm.func"
            {
                for op in f.ops.iter().skip(1) {
                    if let Some(id) = op.id {
                        ensure!(
                            ids.insert(id, (op.line, op.col)).is_none(),
                            "duplicate LLVM op ID {id} in {name}"
                        );
                    }
                }
            }
        }
        if let Some(pos) = head {
            let id = site(w, &name, None, pos)?;
            db.execute(
                "UPDATE gpu_launch SET site=? WHERE kernel=?",
                params![id, name],
            )?;
        }
        let Some(lines) = layout.get(&name) else {
            continue;
        };
        // Two builds can have the same PTX and different SASS schedules.
        // Check the offset convention against every profiled launch.
        let mut q=db.prepare("SELECT p.offset,p.sass FROM gpu_pc p JOIN gpu_launch l ON p.launch=l.id WHERE l.kernel=?")?;
        let mut rows = q.query([&name])?;
        while let Some(r) = rows.next()? {
            let offset: u64 = r.get(0)?;
            if let Some((_, expected)) = lines.get(&offset) {
                let asm: String = r.get(1)?;
                ensure!(
                    opcode(&asm) == Some(expected.as_str()),
                    "SASS mismatch for {name} at +0x{offset:x}"
                );
            }
        }
        let positions = if let Some(entry) = map.as_ref().and_then(|m| m.get(&name)) {
            origins(db, &name, entry, &ids)?
        } else {
            HashMap::new()
        };
        let mut update=db.prepare("UPDATE gpu_pc SET ptx_line=?,site=? WHERE offset=? AND launch IN (SELECT id FROM gpu_launch WHERE kernel=?)")?;
        for (&offset, &(line, _)) in lines {
            let pos = if direct {
                Some((line, 1))
            } else {
                positions.get(&line).copied()
            };
            let id = pos.map(|p| site(w, &name, Some(offset), p)).transpose()?;
            update.execute(params![line, id, offset, name])?;
        }
    }
    Ok(step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_kernel_offsets_and_match_the_report_ptx() -> Result<()> {
        let layout = disassembly(
            br#"
.section .text.add,"ax",@progbits
//## File ".nv_debug_ptx_txt", line 8
 /*0000*/ @P0 BRA target;
 /*0010*/ EXIT;
.section .text.sub,"ax",@progbits
 /*0000*/ MOV R0, R1;
//## File ".nv_debug_ptx_txt", line 15
 /*0010*/ EXIT;
"#
            .as_slice(),
        )?;
        assert_eq!(layout["add"][&0], (8, "BRA".into()));
        assert_eq!(layout["add"][&16].0, 8);
        assert_eq!(layout["sub"][&16].0, 15);
        assert!(!layout["sub"].contains_key(&0));
        let csv = b"Line No,Source\n1,.version 8.8\n2,ret;\n";
        verify_ptx(csv.as_slice(), &[".version 8.8", "ret;"])?;
        assert!(verify_ptx(csv.as_slice(), &[".version 8.8", "trap;"]).is_err());
        assert!(verify_ptx(csv.as_slice(), &[".version 8.8"]).is_err());
        Ok(())
    }

    #[test]
    fn multi_parent_llvm_mapping_conserves_samples_and_keeps_roots_separate() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        db.execute_batch(TABLES)?;
        db.execute_batch("
           INSERT INTO gpu_launch(id,kernel,report_id,context,stream,grid,block,device) VALUES(1,'add','0','','','','','');
           INSERT INTO gpu_pc VALUES(1,0,100,'ADD',5,NULL),(1,16,116,'RET',6,NULL);
           INSERT INTO gpu_value VALUES(1,0,'gpu.samples',21),(1,16,'gpu.samples',3);")?;
        let map: Entry =
            serde_json::from_str(r#"{"start":1,"end":7,"lines":{"5":[9,10],"6":"ptx:decl"}}"#)?;
        let ids = HashMap::from([(9, (17, 3)), (10, (17, 8))]);
        assert!(origins(&db, "add", &map, &ids)?.is_empty());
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
        assert_eq!(publish(&mut w, 4)?, Some(4));
        let total: f64 = db.query_row(
            "SELECT total(value) FROM event WHERE kind='gpu.samples'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(total, 24.);
        let costs: Vec<(u32, u32, f64)> = db
            .prepare("SELECT line,col,value FROM cost WHERE step=4 ORDER BY col")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(costs, [(17, 3, 10.5), (17, 8, 10.5)]);
        let g = Gpu::read(&db, Some(4), "gpu.samples", 8)?;
        assert_eq!(g.with_origin, 24.);
        assert_eq!(g.origins[2].op, "ptx:decl");
        assert_eq!(g.origins[2].line, None);
        Ok(())
    }
}
