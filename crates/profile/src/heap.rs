//! Interpreted Heaptrack files. String, instruction and trace indexes start
//! at one. Allocation info indexes start at zero and can be reused.
use super::*;
use std::io::{BufRead, Read};

fn hex(s: Option<&str>) -> Result<usize> {
    Ok(usize::from_str_radix(
        s.context("missing Heaptrack field")?,
        16,
    )?)
}

pub(super) fn read(w: &mut Writer<'_>, path: &Path) -> Result<()> {
    let mut input = BufReader::new(File::open(path)?);
    let reader: Box<dyn Read> = match input.fill_buf()? {
        [0x1f, 0x8b, ..] => Box::new(flate2::read::MultiGzDecoder::new(input)),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Box::new(zstd::Decoder::new(input)?),
        _ => Box::new(input),
    };
    let mut strings = vec![String::new()];
    let mut ips = vec![(String::new(), None)];
    let mut traces = vec![(0usize, 0usize)];
    let mut stacks = HashMap::new();
    let mut infos = Vec::<(u64, usize, u64)>::new();
    let symbols: std::collections::HashSet<_> =
        w.image.symbols.values().map(|(_, n)| n.as_str()).collect();
    let (mut version, mut t, mut live, mut peak, mut peak_row, mut previous) =
        (0, 0, 0u64, 0, 0, None);
    for line in BufReader::new(reader).split(b'\n') {
        let bytes = line?;
        let line = String::from_utf8_lossy(&bytes);
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("v") => {
                fields.next();
                version = hex(fields.next())?;
                ensure!(
                    (1..=3).contains(&version),
                    "unsupported Heaptrack format {version}"
                );
            }
            Some("s") => {
                let text = line.strip_prefix("s ").context("invalid string")?;
                let text = if version >= 3 {
                    let (size, text) = text.split_once(' ').context("missing sized string")?;
                    ensure!(
                        hex(Some(size))? == bytes.len() - 3 - size.len(),
                        "invalid string length"
                    );
                    text
                } else {
                    text
                };
                strings.push(text.to_owned());
            }
            Some("i") => {
                let ip = hex(fields.next())?;
                let module = hex(fields.next())?;
                let sym = fields
                    .next()
                    .map(|s| hex(Some(s)))
                    .transpose()?
                    .unwrap_or(0);
                let name = strings.get(sym).context("invalid function string")?;
                let module = strings.get(module).context("invalid module string")?;
                let site = if symbols.contains(name.as_str()) {
                    Some(w.site(name, None)?)
                } else {
                    None
                };
                ips.push((format!("{ip:x} {module} {name}"), site));
            }
            Some("t") => {
                let ip = hex(fields.next())?;
                let parent = hex(fields.next())?;
                ensure!(
                    parent < traces.len() && ip < ips.len(),
                    "invalid Heaptrack trace"
                );
                traces.push((ip, parent));
            }
            Some("a") => {
                let size = hex(fields.next())? as u64;
                let trace = hex(fields.next())?;
                ensure!(trace < traces.len(), "invalid allocation stack");
                infos.push((size, trace, 0));
            }
            Some("c") => {
                let next = (hex(fields.next())? as u64)
                    .checked_mul(1_000_000)
                    .context("timestamp overflow")?;
                ensure!(next >= t, "Heaptrack clock moved backwards");
                t = next;
            }
            Some(op @ ("+" | "-")) => {
                ensure!(version > 0, "expected an interpreted Heaptrack recording");
                let index = hex(fields.next())?;
                let (size, trace, count) =
                    infos.get_mut(index).context("invalid allocation index")?;
                let (stack, site) = if let Some(&cached) = stacks.get(trace) {
                    cached
                } else {
                    let mut frames = vec![];
                    let mut id = *trace;
                    let mut site = None;
                    while id != 0 {
                        let (ip, parent) = traces[id];
                        let (frame, matched) = &ips[ip];
                        frames.push(frame.as_str());
                        site = site.or(*matched);
                        id = parent;
                    }
                    let stack = if frames.is_empty() {
                        None
                    } else {
                        Some(w.stack(&frames.join("\n"))?)
                    };
                    stacks.insert(*trace, (stack, site));
                    (stack, site)
                };
                let allocating = op == "+";
                if allocating {
                    if stack.is_none() {
                        w.note("allocations_without_stack", 1);
                    } else if site.is_none() {
                        w.note("allocations_without_ir_frame", 1);
                    }
                    live = live.checked_add(*size).context("heap size overflow")?;
                    *count += 1;
                    previous = Some(index);
                } else {
                    ensure!(*count > 0, "free with no matching live allocation");
                    *count -= 1;
                    live -= *size;
                    if previous.take() == Some(index) {
                        w.note("temporary_allocations", 1);
                    }
                }
                w.event(Event {
                    kind: if allocating {
                        "allocated.bytes"
                    } else {
                        "freed.bytes"
                    },
                    time: Some(t),
                    value: *size,
                    stack,
                    site,
                    ..Default::default()
                })?;
                if live > peak {
                    peak = live;
                    peak_row = w.db.last_insert_rowid();
                }
            }
            Some("R") => {
                w.db.execute(
                    "INSERT INTO metadata VALUES('rss_pages',?)",
                    [format!("{t} {}", hex(fields.next())?)],
                )?;
            }
            _ => {}
        }
    }
    // The allocations contributing to one global peak can be recovered by
    // summing the allocation/free deltas up to this row in recording order.
    for (key, value) in [
        ("peak.bytes", peak),
        ("peak.row", peak_row as u64),
        ("live.bytes", live),
    ] {
        w.db.execute("INSERT INTO metadata VALUES(?,?)", params![key, value])?;
    }
    Ok(())
}
