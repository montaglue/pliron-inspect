use super::*;
use std::io::BufRead;

#[derive(Clone, Copy)]
struct Start {
    t: u64,
    arg: i64,
    site: Option<i64>,
    stack: Option<i64>,
}

fn interval(w: &Writer<'_>, p: (i32, i32), s: Start, end: u64, kind: &str) -> Result<()> {
    w.event(Event {
        kind,
        value: end - s.t,
        time: Some(s.t),
        pid: Some(p.0),
        tid: Some(p.1),
        stack: s.stack,
        site: s.site,
        ..Default::default()
    })
}

pub(super) fn read(w: &mut Writer<'_>, path: &Path) -> Result<()> {
    let mut lines = BufReader::new(File::open(path)?).lines();
    let hdr = lines.next().context("missing eBPF header")??;
    ensure!(
        hdr == format!("pliron-ebpf 1 monotonic {}", w.image.sha),
        "wrong eBPF version, clock or executable digest"
    );
    // Different CPU buffers may arrive out of order.
    w.db.execute_batch("CREATE TEMP TABLE probes(t INTEGER,pid INTEGER,tid INTEGER,op TEXT,arg INTEGER,stack INTEGER,site INTEGER)")?;
    let names: std::collections::HashSet<_> =
        w.image.symbols.values().map(|(_, s)| s.as_str()).collect();
    while let Some(header) = lines.next() {
        let header = header?;
        let mut parts = header.split_whitespace();
        let Some(op) = parts.next() else { continue };
        if op == "Lost" {
            w.note("lost", parts.next().context("missing lost count")?.parse()?);
            continue;
        }
        ensure!(
            matches!(op, "out" | "wake" | "in" | "enter" | "exit"),
            "unknown eBPF event {op}"
        );
        let mut next = || parts.next().context("incomplete eBPF event");
        let t: u64 = next()?.parse()?;
        let pid: i32 = next()?.parse()?;
        let tid: i32 = next()?.parse()?;
        let arg: i64 = next()?.parse()?;
        let mut frames = parts.collect::<Vec<_>>().join(" ");
        loop {
            let line = lines.next().context("truncated eBPF stack")??;
            if line == "." {
                break;
            }
            frames.push('\n');
            frames.push_str(&line);
        }
        let mut site = None;
        for token in frames.split_whitespace() {
            if let Some((name, offset)) = token.rsplit_once('+')
                && names.contains(name)
            {
                let off = if let Some(hex) = offset.strip_prefix("0x") {
                    u64::from_str_radix(hex, 16)?
                } else {
                    offset.parse()?
                };
                // An unwound caller generally points just beyond its call.
                site = Some(w.site(name, Some(off.saturating_sub(1)))?);
                break;
            }
        }
        let stack = if frames.trim().is_empty() {
            None
        } else {
            Some(w.stack(&frames)?)
        };
        w.db.prepare_cached("INSERT INTO probes VALUES(?,?,?,?,?,?,?)")?
            .execute(params![t, pid, tid, op, arg, stack, site])?;
    }
    let mut waits = HashMap::<_, (Start, Option<u64>)>::new();
    let mut calls = HashMap::new();
    let mut stmt = w.db.prepare("SELECT * FROM probes ORDER BY t,rowid")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let s = Start {
            t: row.get(0)?,
            arg: row.get(4)?,
            stack: row.get(5)?,
            site: row.get(6)?,
        };
        let p = (row.get::<_, i32>(1)?, row.get::<_, i32>(2)?);
        match row.get::<_, String>(3)?.as_str() {
            "out" => {
                if waits.insert(p, (s, None)).is_some() {
                    w.note("incomplete_wait", 1)
                }
            }
            "wake" => {
                if let Some((_, wake)) = waits.get_mut(&p) {
                    wake.get_or_insert(s.t);
                }
            }
            "in" => {
                if let Some((start, wake)) = waits.remove(&p) {
                    if let Some(t) = wake {
                        interval(w, p, start, t, "blocked.ns")?;
                        interval(w, p, Start { t, ..start }, s.t, "runnable.ns")?;
                    } else if matches!(start.arg, 0 | 256) {
                        interval(w, p, start, s.t, "runnable.ns")?;
                    } else {
                        w.note("missing_wakeup", 1);
                        interval(w, p, start, s.t, "offcpu.ns")?;
                    }
                } else {
                    w.note("incomplete_wait", 1)
                }
            }
            "enter" => {
                if calls.insert(p, s).is_some() {
                    w.note("incomplete_syscall", 1)
                }
            }
            "exit" => {
                if let Some(start) = calls.remove(&p).filter(|x| x.arg == s.arg) {
                    interval(w, p, start, s.t, &format!("syscall.{}.ns", s.arg))?;
                } else {
                    w.note("incomplete_syscall", 1)
                }
            }
            _ => unreachable!(),
        }
    }
    if !waits.is_empty() {
        w.note("incomplete_wait", waits.len() as u64);
    }
    if !calls.is_empty() {
        w.note("incomplete_syscall", calls.len() as u64);
    }
    Ok(())
}
