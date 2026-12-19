//! Launch counters, observed PCs and weighted source origins are different
//! scopes. A percentage or an occupancy limit is never an operation cost.
use super::*;

#[derive(Clone, Serialize)]
pub struct Gpu {
    pub step: Option<usize>,
    pub launch_count: usize,
    pub launches: Vec<Launch>,
    pub metric: String,
    pub instructions: Vec<Instruction>,
    pub origins: Vec<Origin>,
    pub stalls: BTreeMap<String, f64>,
    pub weight: f64,
    pub with_ptx: f64,
    pub with_origin: f64,
}
#[derive(Clone, Serialize)]
pub struct Launch {
    pub launch: usize,
    pub report_id: String,
    pub kernel: String,
    pub pid: Option<i32>,
    pub device: String,
    pub context: String,
    pub stream: String,
    pub grid: String,
    pub block: String,
    pub duration_ns: Option<f64>,
    pub line: Option<u32>,
    pub counter_count: usize,
    pub counters: Vec<Counter>,
}
#[derive(Clone, Serialize)]
pub struct Counter {
    pub name: String,
    pub value: String,
    pub unit: String,
}
#[derive(Clone, Serialize)]
pub struct Instruction {
    pub launch: usize,
    pub kernel: String,
    pub offset: u64,
    pub address: String,
    pub sass: String,
    pub ptx_line: Option<u32>,
    pub line: Option<u32>,
    pub value: f64,
}
#[derive(Clone, Serialize)]
pub struct Origin {
    pub kernel: String,
    pub op: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub value: f64,
}

impl Gpu {
    pub(crate) fn read(
        db: &Connection,
        step: Option<usize>,
        selected: &str,
        limit: usize,
    ) -> Result<Self> {
        let launch_count = db.query_row("SELECT count(*) FROM gpu_launch", [], |r| r.get(0))?;
        let mut launches = db
            .prepare(
                "SELECT l.id,report_id,kernel,pid,device,context,stream,grid,block,duration_ns,s.line,
                        (SELECT count(*) FROM gpu_counter c WHERE c.launch=l.id)
                 FROM gpu_launch l LEFT JOIN site s ON l.site=s.id
                 ORDER BY duration_ns DESC,l.id LIMIT ?",
            )?
            .query_map([limit], |r| {
                Ok(Launch {
                    launch: r.get(0)?,
                    report_id: r.get(1)?,
                    kernel: r.get(2)?,
                    pid: r.get(3)?,
                    device: r.get(4)?,
                    context: r.get(5)?,
                    stream: r.get(6)?,
                    grid: r.get(7)?,
                    block: r.get(8)?,
                    duration_ns: r.get(9)?,
                    line: r.get(10)?,
                    counter_count: r.get(11)?,
                    counters: Vec::new(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut counters=db.prepare("SELECT name,raw,unit FROM gpu_counter WHERE launch=? AND name IN
            ('sm__warps_active.avg.pct_of_peak_sustained_active','sm__throughput.avg.pct_of_peak_sustained_elapsed',
             'gpu__compute_memory_throughput.avg.pct_of_peak_sustained_elapsed','dram__throughput.avg.pct_of_peak_sustained_elapsed',
             'l1tex__t_sector_hit_rate.pct','lts__t_sector_hit_rate.pct','launch__registers_per_thread',
             'launch__shared_mem_per_block','device__attribute_display_name','smsp__pcsamp_sample_count')
             ORDER BY name")?;
        for l in &mut launches {
            l.counters = counters
                .query_map([l.launch], |r| {
                    Ok(Counter {
                        name: r.get(0)?,
                        value: r.get(1)?,
                        unit: r.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
        }
        let metric = if matches!(selected, "gpu.duration.ns" | "gpu.launches") {
            db.query_row(
                "SELECT CASE WHEN EXISTS(SELECT 1 FROM gpu_value WHERE metric='gpu.samples')
                THEN 'gpu.samples' ELSE 'gpu.instructions' END",
                [],
                |r| r.get::<_, String>(0),
            )?
        } else {
            selected.into()
        };
        let instructions = db
            .prepare(
                "SELECT v.launch,kernel,v.offset,p.pc,sass,ptx_line,s.line,v.value
                 FROM gpu_value v JOIN gpu_pc p USING(launch,offset) JOIN gpu_launch l ON l.id=v.launch
                 LEFT JOIN site s ON s.id=p.site WHERE v.metric=?
                 ORDER BY v.value DESC,v.launch,v.offset LIMIT ?",
            )?
            .query_map(params![metric,limit], |r| {
                Ok(Instruction {
                    launch: r.get(0)?,
                    kernel: r.get(1)?,
                    offset: r.get(2)?,
                    address: format!("0x{:x}",r.get::<_,i64>(3)? as u64),
                    sass: r.get(4)?,
                    ptx_line: r.get(5)?,
                    line: r.get(6)?,
                    value: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let origins = db
            .prepare(
                "SELECT l.kernel,o.op,o.line,o.col,total(v.value*o.share) AS weight
                 FROM gpu_value v JOIN gpu_pc p USING(launch,offset) JOIN gpu_launch l ON l.id=v.launch
                 JOIN gpu_origin o ON o.kernel=l.kernel AND o.ptx_line=p.ptx_line
                 WHERE v.metric=? GROUP BY l.kernel,o.op,o.line,o.col
                 ORDER BY weight DESC,l.kernel,o.op LIMIT ?",
            )?
            .query_map(params![metric,limit],|r| {
                Ok(Origin {
                    kernel:r.get(0)?,
                    op:r.get(1)?,
                    line:r.get(2)?,
                    column:r.get(3)?,
                    value:r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let (weight,with_ptx,with_origin)=db.query_row("SELECT total(v.value),
            total(v.value) FILTER (WHERE p.ptx_line IS NOT NULL),
            total(v.value) FILTER (WHERE EXISTS(SELECT 1 FROM gpu_origin o WHERE o.kernel=l.kernel AND o.ptx_line=p.ptx_line))
            FROM gpu_value v JOIN gpu_pc p USING(launch,offset) JOIN gpu_launch l ON v.launch=l.id
            WHERE v.metric=?",[&metric],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        let stalls=db.prepare("SELECT metric,total(value) FROM gpu_value WHERE metric LIKE 'gpu.stall.%' GROUP BY metric")?
            .query_map([],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            step,
            launch_count,
            launches,
            metric,
            instructions,
            origins,
            stalls,
            weight,
            with_ptx,
            with_origin,
        })
    }
}
