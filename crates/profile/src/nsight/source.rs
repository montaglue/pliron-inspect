//! Associate source sections with launches in report order. Some versions of
//! ncu print the same SASS table several times per launch. Never deduplicate
//! distinct launches just because the kernel name or sample counts repeat.
use super::*;

fn repetitions(kernels: &[String], sections: &[(String, Sha256)]) -> Option<usize> {
    if kernels.is_empty() || sections.is_empty() || !sections.len().is_multiple_of(kernels.len()) {
        return None;
    }
    let copies = sections.len() / kernels.len();
    for (kernel, group) in kernels.iter().zip(sections.chunks_exact(copies)) {
        let first = group[0].1.clone().finalize();
        if group
            .iter()
            .any(|(name, d)| name != kernel || d.clone().finalize() != first)
        {
            return None;
        }
    }
    Some(copies)
}

fn metrics(header: &StringRecord) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (name, key) in [
        ("Warp Stall Sampling (All Samples)", "gpu.samples"),
        ("Sampling Data (All)", "gpu.samples"),
        ("# Samples", "gpu.samples"),
        (
            "Warp Stall Sampling (Not-issued Samples)",
            "gpu.not_issued.samples",
        ),
        ("Instructions Executed", "gpu.instructions"),
        ("Thread Instructions Executed", "gpu.thread_instructions"),
        (
            "Predicated-On Thread Instructions Executed",
            "gpu.predicated_instructions",
        ),
        ("Divergent Branches", "gpu.divergent_branches"),
    ] {
        if let Some(i) = column(header, name)
            && !out.iter().any(|(_, k)| k == key)
        {
            out.push((i, key.to_owned()));
        }
    }
    for (i, name) in header.iter().enumerate() {
        if let Some(reason) = name.strip_prefix("stall_")
            && !reason.contains('(')
        {
            out.push((i, format!("gpu.stall.{reason}")));
        }
    }
    out
}

pub(super) fn parse(w: &mut Writer<'_>, mut input: impl io::Read + Seek) -> Result<()> {
    let db = w.db;
    let kernels = db
        .prepare("SELECT kernel FROM gpu_launch ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let mut sections = Vec::new();
    for row in records(&mut input) {
        let row = row?;
        if row.get(0) == Some("Kernel Name") {
            sections.push((
                row.get(1).context("missing SASS kernel name")?.to_owned(),
                Sha256::new(),
            ));
        }
        if let Some((_, digest)) = sections.last_mut() {
            for s in &row {
                digest.update(s.as_bytes());
                digest.update([0]);
            }
        }
    }
    let Some(copies) = repetitions(&kernels, &sections) else {
        w.note(
            if sections.is_empty() {
                "nsight_no_sass"
            } else {
                "nsight_ambiguous_sass_sections"
            },
            1,
        );
        return Ok(());
    };
    input.rewind()?;
    let mut section = 0usize;
    let mut base = None;
    let mut columns = Vec::new();
    let mut source = None;
    let mut pc = db.prepare("INSERT INTO gpu_pc VALUES(?,?,?,?,NULL,NULL)")?;
    let mut value = db.prepare("INSERT INTO gpu_value VALUES(?,?,?,?)")?;
    for row in records(input) {
        let row = row?;
        if row.get(0) == Some("Kernel Name") {
            section += 1;
            base = None;
            source = None;
            continue;
        }
        if section == 0 || !(section - 1).is_multiple_of(copies) {
            continue;
        }
        let launch = (section - 1) / copies + 1;
        if row.get(0) == Some("Address") {
            columns = metrics(&row);
            source = column(&row, "Source");
            continue;
        }
        let (Some(source), Some(hex)) = (source, row.get(0).and_then(|s| s.strip_prefix("0x")))
        else {
            continue;
        };
        let addr = u64::from_str_radix(hex, 16)?;
        let offset = addr
            .checked_sub(*base.get_or_insert(addr))
            .context("unordered Nsight SASS addresses")?;
        pc.execute(params![
            launch,
            offset,
            addr as i64,
            row.get(source).context("missing SASS instruction")?.trim()
        ])?;
        for (i, key) in &columns {
            let s = row.get(*i).context("short Nsight source row")?;
            if matches!(s, "" | "0" | "-" | "n/a" | "N/A") {
                continue;
            }
            let Ok(n) = s.replace(',', "").parse::<u64>() else {
                w.note("nsight_unparsed_count", 1);
                continue;
            };
            if n > 0 {
                value.execute(params![launch, offset, key, n])?;
            }
        }
    }
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM gpu_value)", [], |r| {
        r.get::<_, bool>(0)
    })? {
        w.note("nsight_no_instruction_weights", 1);
    }
    Ok(())
}
