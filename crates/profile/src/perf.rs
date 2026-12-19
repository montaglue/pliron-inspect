use super::*;
use linux_perf_data::{
    PerfFileReader, PerfFileRecord,
    linux_perf_event_reader::{
        BranchSampleFormat, Endianness, EventRecord, Mmap2FileId, ReadFormat, RecordParseInfo,
        RecordType, SampleFormat as F, SamplingPolicy,
    },
};
use std::io::BufRead;

#[derive(Clone, Copy)]
struct Mapping {
    base: u64,
    len: u64,
    offset: u64,
    target: bool,
}

// Resolve both endpoints in the address space active at the sample, before
// later execs or remappings can reuse the same virtual addresses.
fn resolve(
    w: &mut Writer<'_>,
    mappings: &HashMap<i32, Vec<Mapping>>,
    pid: Option<i32>,
    ip: Option<u64>,
) -> Result<Option<i64>> {
    if let (Some(pid), Some(ip)) = (pid, ip)
        && let Some(m) = mappings
            .get(&pid)
            .and_then(|v| v.iter().rev().find(|m| ip >= m.base && ip - m.base < m.len))
        && m.target
        && let Some(off) = m.offset.checked_add(ip - m.base)
        && let Some((name, delta)) = w.image.resolve(off)
    {
        return Ok(Some(w.site(name, Some(delta))?));
    }
    Ok(None)
}

fn kind(name: &str) -> &str {
    let ev = name
        .split('/')
        .nth(1)
        .filter(|s| !s.is_empty())
        .unwrap_or(name);
    match ev.split(':').next().unwrap_or(ev) {
        "cycles" | "cpu-cycles" => "cycles",
        "instructions" => "instructions",
        _ => name,
    }
}

pub(super) fn read(w: &mut Writer<'_>, path: &Path) -> Result<()> {
    let PerfFileReader {
        mut perf_file,
        mut record_iter,
    } = PerfFileReader::parse_file(BufReader::new(File::open(path)?))?;
    ensure!(
        !w.image.id.is_empty(),
        "perf attribution requires an executable with a build ID"
    );
    let ids: HashMap<_, _> = perf_file
        .build_ids()?
        .into_values()
        .map(|m| (m.path, m.build_id))
        .collect();
    let mut verified = false;
    let mut mappings = HashMap::<i32, Vec<Mapping>>::new();
    w.db.execute_batch("CREATE TABLE module(pid INTEGER,base INTEGER,length INTEGER,file_offset INTEGER,path BLOB,build_id BLOB);
        CREATE TABLE branch(event INTEGER,ordinal INTEGER,source INTEGER,target INTEGER,flags INTEGER,source_site INTEGER,target_site INTEGER);
        CREATE TABLE memory(event INTEGER,weight INTEGER,data_src INTEGER,phys_addr INTEGER);
        CREATE TABLE perf_event(event INTEGER PRIMARY KEY,attribute INTEGER);")?;
    let mut attrs = vec![];
    for (i, a) in perf_file.event_attributes().iter().enumerate() {
        let name = a
            .name()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("event-{i}"));
        w.db.execute(
            "INSERT INTO metadata VALUES(?,?)",
            params![format!("event-{i}"), format!("{name} {:?}", a.attr)],
        )?;
        attrs.push((
            kind(&name).to_owned(),
            match a.attr.sampling_policy {
                SamplingPolicy::Period(p) => Some(p.get()),
                _ => None,
            },
        ));
    }
    while let Some(rec) = record_iter.next_record(&mut perf_file)? {
        let PerfFileRecord::EventRecord { attr_index, record } = rec else {
            continue;
        };
        if record.record_type == RecordType::SAMPLE {
            let (metric, period) = attrs.get(attr_index).context("unknown event attribute")?;
            let data = record.data.as_slice();
            let sample = decode(&data, record.parse_info)?;
            let site = resolve(w, &mappings, sample.pid, sample.ip)?;
            let stack = sample.chain.as_deref().map(|s| w.stack(s)).transpose()?;
            let period = sample.period.or(*period);
            let unweighted;
            let kind = if period.is_none() {
                unweighted = format!("{metric}.samples");
                &unweighted
            } else {
                metric
            };
            w.event(Event {
                kind,
                value: period.unwrap_or(1),
                time: sample.time,
                pid: sample.pid,
                tid: sample.tid,
                cpu: sample.cpu,
                ip: sample.ip,
                addr: sample.addr,
                stack,
                site,
                detail: sample.raw,
            })?;
            let id = w.db.last_insert_rowid();
            w.db.prepare_cached("INSERT INTO perf_event VALUES(?,?)")?
                .execute(params![id, attr_index])?;
            for (i, (from, to, flags)) in sample.branches.into_iter().enumerate() {
                let source = resolve(w, &mappings, sample.pid, Some(from))?;
                let target = resolve(w, &mappings, sample.pid, Some(to))?;
                w.db.prepare_cached("INSERT INTO branch VALUES(?,?,?,?,?,?,?)")?
                    .execute(params![
                        id,
                        i,
                        from as i64,
                        to as i64,
                        flags as i64,
                        source,
                        target
                    ])?;
            }
            if sample.weight.is_some() || sample.data_src.is_some() || sample.phys_addr.is_some() {
                w.db.prepare_cached("INSERT INTO memory VALUES(?,?,?,?)")?
                    .execute(params![
                        id,
                        sample.weight.map(|v| v as i64),
                        sample.data_src.map(|v| v as i64),
                        sample.phys_addr.map(|v| v as i64)
                    ])?;
            }
            continue;
        }
        let mut map = |pid,
                       base: u64,
                       len: u64,
                       offset: u64,
                       path: &[u8],
                       id: Option<Vec<u8>>|
         -> Result<()> {
            let id = id.as_ref().or_else(|| ids.get(path));
            let target = id == Some(&w.image.id);
            verified |= target;
            mappings.entry(pid).or_default().push(Mapping {
                base,
                len,
                offset,
                target,
            });
            w.db.execute(
                "INSERT INTO module VALUES(?,?,?,?,?,?)",
                params![pid, base as i64, len as i64, offset as i64, path, id],
            )?;
            Ok(())
        };
        match record.parse()? {
            EventRecord::Mmap(m) => map(
                m.pid,
                m.address,
                m.length,
                m.page_offset,
                &m.path.as_slice(),
                None,
            )?,
            EventRecord::Mmap2(m) => map(
                m.pid,
                m.address,
                m.length,
                m.page_offset,
                &m.path.as_slice(),
                if let Mmap2FileId::BuildId(id) = m.file_id {
                    Some(id)
                } else {
                    None
                },
            )?,
            EventRecord::Comm(c) if c.is_execve => {
                mappings.remove(&c.pid);
            }
            EventRecord::Fork(f) if f.pid != f.ppid => {
                if let Some(parent) = mappings.get(&f.ppid).cloned() {
                    mappings.insert(f.pid, parent);
                }
            }
            EventRecord::Exit(f) if f.pid == f.tid => {
                mappings.remove(&f.pid);
            }
            EventRecord::Throttle(t) | EventRecord::Unthrottle(t) => {
                let key = if record.record_type == RecordType::THROTTLE {
                    "throttle"
                } else {
                    "unthrottle"
                };
                w.note(key, 1);
                w.db.prepare_cached("INSERT INTO health VALUES(?,?,?,1)")?
                    .execute(params![t.timestamp, key, t.id as i64])?;
            }
            EventRecord::Lost(l) => {
                w.note("lost", l.count);
                w.db.execute(
                    "INSERT INTO health VALUES(NULL,'lost',?,?)",
                    params![l.id as i64, l.count],
                )?;
            }
            EventRecord::Raw(r) if r.record_type == RecordType::LOST_SAMPLES => {
                let data = r.data.as_slice();
                let count = Cursor(&data, r.parse_info.endian).word()?;
                w.note("lost_samples", count);
                w.db.execute(
                    "INSERT INTO health VALUES(NULL,'lost_samples',NULL,?)",
                    [count],
                )?;
            }
            _ => {}
        }
    }
    ensure!(
        verified,
        "no perf module matches this executable's build ID"
    );
    Ok(())
}

// The upstream typed sample discards branch entries, weight and data source.
// Decode the kernel ABI in field order, keeping additional raw data in the recording.
struct Cursor<'a>(&'a [u8], Endianness);
impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (v, rest) = self
            .0
            .split_at_checked(n)
            .context("truncated perf sample")?;
        self.0 = rest;
        Ok(v)
    }
    fn word(&mut self) -> Result<u64> {
        let v = self.take(8)?.try_into()?;
        Ok(match self.1 {
            Endianness::LittleEndian => u64::from_le_bytes(v),
            Endianness::BigEndian => u64::from_be_bytes(v),
        })
    }
    fn half(&mut self) -> Result<u32> {
        let v = self.take(4)?.try_into()?;
        Ok(match self.1 {
            Endianness::LittleEndian => u32::from_le_bytes(v),
            Endianness::BigEndian => u32::from_be_bytes(v),
        })
    }
    fn regs(&mut self, n: u8) -> Result<()> {
        if self.word()? != 0 {
            self.take(n as usize * 8)?;
        }
        Ok(())
    }
}
#[derive(Default)]
struct Sample<'a> {
    ip: Option<u64>,
    pid: Option<i32>,
    tid: Option<i32>,
    time: Option<u64>,
    addr: Option<u64>,
    cpu: Option<u32>,
    period: Option<u64>,
    chain: Option<String>,
    raw: Option<&'a [u8]>,
    branches: Vec<(u64, u64, u64)>,
    weight: Option<u64>,
    data_src: Option<u64>,
    phys_addr: Option<u64>,
}
fn decode(bytes: &[u8], info: RecordParseInfo) -> Result<Sample<'_>> {
    let f = info.sample_format;
    let mut c = Cursor(bytes, info.endian);
    let mut s = Sample::default();
    macro_rules! optional {
        ($flag:ident) => {
            if f.contains(F::$flag) {
                Some(c.word()?)
            } else {
                None
            }
        };
    }
    optional!(IDENTIFIER);
    s.ip = optional!(IP);
    if f.contains(F::TID) {
        s.pid = Some(c.half()? as i32);
        s.tid = Some(c.half()? as i32);
    }
    s.time = optional!(TIME);
    s.addr = optional!(ADDR);
    optional!(ID);
    optional!(STREAM_ID);
    if f.contains(F::CPU) {
        s.cpu = Some(c.half()?);
        c.half()?;
    }
    s.period = optional!(PERIOD);
    if f.contains(F::READ) {
        let r = info.read_format;
        let n = if r.contains(ReadFormat::GROUP) {
            c.word()?
        } else {
            1
        };
        for _ in 0..(r.bits() & 3).count_ones() {
            c.word()?;
        }
        for _ in 0..n {
            c.word()?;
            for _ in 0..(r.bits() & 0x14).count_ones() {
                c.word()?;
            }
        }
    }
    if f.contains(F::CALLCHAIN) {
        let mut chain = vec![];
        for _ in 0..c.word()? {
            chain.push(format!("{:x}", c.word()?));
        }
        s.chain = Some(chain.join(" "));
    }
    if f.contains(F::RAW) {
        let n = c.half()?;
        s.raw = Some(c.take(n as usize)?);
    }
    if f.contains(F::BRANCH_STACK) {
        let n = c.word()?;
        if info
            .branch_sample_format
            .contains(BranchSampleFormat::HW_INDEX)
        {
            c.word()?;
        }
        for _ in 0..n {
            s.branches.push((c.word()?, c.word()?, c.word()?));
        }
        if info.branch_sample_format.bits() & (1 << 19) != 0 {
            for _ in 0..n {
                c.word()?;
            }
        }
    }
    if f.contains(F::REGS_USER) {
        c.regs(info.user_regs_count)?;
    }
    if f.contains(F::STACK_USER) {
        let n = c.word()?;
        if n > 0 {
            c.take(n.try_into()?)?;
            c.word()?;
        }
    }
    if f.contains(F::WEIGHT) || f.bits() & (1 << 24) != 0 {
        s.weight = Some(c.word()?);
    }
    s.data_src = optional!(DATA_SRC);
    optional!(TRANSACTION);
    if f.contains(F::REGS_INTR) {
        c.regs(info.intr_regs_count)?;
    }
    s.phys_addr = optional!(PHYS_ADDR);
    Ok(s)
}

/// perf stat -x ';' --no-big-num, with optional -I interval timestamps.
pub(super) fn stat(w: &mut Writer<'_>, path: &Path) -> Result<()> {
    for line in BufReader::new(File::open(path)?).lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<_> = line.split(';').map(str::trim).collect();
        ensure!(fields.len() >= 5, "expected perf stat -x ';' output");
        let interval = fields[1].starts_with('<') || fields[1].parse::<f64>().is_ok();
        let time = if interval {
            Some((fields[0].parse::<f64>()? * 1e9) as u64)
        } else {
            None
        };
        let f = &fields[usize::from(interval)..];
        if f[0].starts_with('<') {
            w.note(&format!("{} {}", f[2], f[0]), 1);
            continue;
        }
        let value = f[0].parse::<f64>()?;
        ensure!(value.is_finite() && value >= 0., "invalid counter");
        w.db.execute(
            "INSERT INTO event(time_ns,kind,value,detail) VALUES(?,?,?,?)",
            params![time, f[2], value, line.as_bytes()],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use linux_perf_data::linux_perf_event_reader::PerfEventAttr;
    #[test]
    fn endpoint_resolution_observes_pid_and_remappings() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        let image = Image {
            sha: String::new(),
            id: vec![],
            symbols: BTreeMap::from([(80, (16, "work".into()))]),
        };
        let mut writer = Writer {
            db: &db,
            image: &image,
            diagnostics: BTreeMap::new(),
            sites: HashMap::new(),
        };
        let mapping = Mapping {
            base: 4096,
            len: 64,
            offset: 64,
            target: true,
        };
        let mut maps = HashMap::from([(7, vec![mapping])]);
        let addr = Some(4096 + 20);
        let id = resolve(&mut writer, &maps, Some(7), addr)?.unwrap();
        assert_eq!(writer.sites["work"][&Some(4)], id);
        assert_eq!(resolve(&mut writer, &maps, Some(8), addr)?, None);
        assert_eq!(resolve(&mut writer, &maps, Some(7), Some(4096 + 32))?, None);
        maps.get_mut(&7).unwrap().push(Mapping {
            target: false,
            ..mapping
        });
        assert_eq!(resolve(&mut writer, &maps, Some(7), addr)?, None);
        Ok(())
    }

    #[test]
    fn branch_and_memory_samples_survive_decode() -> Result<()> {
        let mut raw = [0u8; 64];
        raw[4] = 64;
        let (mut attr, _) = PerfEventAttr::parse::<_, byteorder::LittleEndian>(&raw[..])?;
        attr.sample_format = F::IP
            | F::TID
            | F::TIME
            | F::ADDR
            | F::CPU
            | F::PERIOD
            | F::CALLCHAIN
            | F::BRANCH_STACK
            | F::WEIGHT
            | F::DATA_SRC
            | F::PHYS_ADDR;
        let info = RecordParseInfo::new(&attr, Endianness::LittleEndian);
        let bytes: Vec<_> = [
            0x80,
            2 << 32 | 1,
            123,
            0x90,
            4,
            65,
            2,
            0x80,
            0x30,
            1,
            0x10,
            0x20,
            3,
            40,
            9,
            0x9000u64,
        ]
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .collect();
        let s = decode(&bytes, info)?;
        assert_eq!(
            (s.ip, s.pid, s.tid, s.time, s.addr, s.cpu, s.period),
            (
                Some(128),
                Some(1),
                Some(2),
                Some(123),
                Some(144),
                Some(4),
                Some(65)
            )
        );
        assert_eq!(s.branches, [(16, 32, 3)]);
        assert_eq!(s.chain.as_deref(), Some("80 30"));
        assert_eq!(
            (s.weight, s.data_src, s.phys_addr),
            (Some(40), Some(9), Some(0x9000))
        );
        assert!(decode(&bytes[..bytes.len() - 1], info).is_err());
        Ok(())
    }
}
