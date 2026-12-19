//! Aggregate raw observations at their recorded scope. Nothing here is
//! propagated to earlier steps. Keep independent event units separate.
use super::RelatedCost;
use crate::{Collector, Run};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Clone, Serialize, Default)]
pub struct Evidence {
    pub events: Vec<EventSummary>,
    pub functions: Vec<FunctionCost>,
    pub threads: Vec<ThreadCost>,
    pub stacks: Vec<PathCost>,
    pub branches: Vec<Branch>,
    pub memory: Vec<Memory>,
    pub heap: Option<Heap>,
    pub gpu: Option<crate::nsight::Gpu>,
    pub durations: Option<Durations>,
}

#[derive(Clone, Serialize)]
pub struct EventSummary {
    pub metric: String,
    pub observations: u64,
    pub total: f64,
    pub max: f64,
    pub mapped: u64,
    pub mapped_value: f64,
    pub with_stack: u64,
}

#[derive(Clone, Serialize)]
pub struct FunctionCost {
    pub symbol: String,
    pub value: f64,
    pub count: u64,
    pub hottest_line: Option<u32>,
    pub other_runs: Vec<RelatedCost>,
}

/// Nearest-rank quantiles of the selected eBPF interval, in nanoseconds.
#[derive(Clone, Serialize)]
pub struct Durations {
    pub p50: u64,
    pub p95: u64,
    pub p99: u64,
}

#[derive(Clone, Serialize)]
pub struct ThreadCost {
    pub pid: Option<i32>,
    pub tid: i32,
    pub count: u64,
    pub value: f64,
    pub longest: f64,
}

#[derive(Clone, Serialize)]
pub struct PathCost {
    pub stack: String,
    pub count: u64,
    pub value: f64,
}

#[derive(Clone, Serialize)]
pub struct Branch {
    pub pid: Option<i32>,
    pub source: String,
    pub target: String,
    pub source_line: Option<u32>,
    pub target_line: Option<u32>,
    pub observations: u64,
    pub mispredicted: u64,
    pub predicted: u64,
}
#[derive(Clone, Serialize)]
pub struct Memory {
    pub line: Option<u32>,
    pub data_source: Option<String>,
    pub samples: u64,
    pub addresses: u64,
}

#[derive(Clone, Serialize)]
pub struct Heap {
    pub allocations: u64,
    pub allocated_bytes: u64,
    pub peak_bytes: u64,
    pub peak_time_ns: Option<u64>,
    pub final_live_bytes: u64,
    pub sites: Vec<HeapSite>,
}
#[derive(Clone, Serialize)]
pub struct HeapSite {
    pub symbol: Option<String>,
    pub line: Option<u32>,
    pub allocations: u64,
    pub allocated_bytes: u64,
    pub peak_live_bytes: u64,
    pub final_live_bytes: u64,
}

fn address(v: i64) -> String {
    format!("0x{:x}", v as u64)
}

impl Evidence {
    // Heaptrack can identify a function without identifying a particular
    // operation. Keep that comparison at symbol granularity.
    pub(super) fn add_functions(&mut self, index: usize, other: &Run) -> Result<()> {
        if matches!(other.collector, Collector::Stat) {
            return Ok(());
        }
        let db = other.open()?;
        let symbols: Vec<_> = self.functions.iter().map(|f| f.symbol.as_str()).collect();
        let mut stmt = db.prepare(
            "SELECT s.symbol,e.kind,total(e.value)
            FROM site s JOIN event e ON s.id=e.site WHERE s.line IS NOT NULL
            AND s.symbol IN (SELECT value FROM json_each(?))
            GROUP BY s.symbol,e.kind",
        )?;
        let mut rows = stmt.query([serde_json::to_string(&symbols)?])?;
        let mut by_name = BTreeMap::<String, BTreeMap<String, f64>>::new();
        while let Some(row) = rows.next()? {
            by_name
                .entry(row.get(0)?)
                .or_default()
                .insert(row.get(1)?, row.get(2)?);
        }
        for f in &mut self.functions {
            if let Some(metrics) = by_name.remove(&f.symbol) {
                f.other_runs.push(RelatedCost {
                    run: index,
                    collector: other.collector,
                    analysis_version: other.analysis_version,
                    recording_sha256: other.recording_sha256.clone(),
                    metrics,
                });
            }
        }
        Ok(())
    }

    pub(super) fn read(db: &Connection, run: &Run, metric: &str, limit: usize) -> Result<Self> {
        let events = db
            .prepare(
                "SELECT kind,count(*),total(value),max(value),count(s.line),
          total(value) FILTER (WHERE s.line IS NOT NULL),count(e.stack)
          FROM event e LEFT JOIN site s ON e.site=s.id GROUP BY kind ORDER BY kind",
            )?
            .query_map([], |r| {
                Ok(EventSummary {
                    metric: r.get(0)?,
                    observations: r.get(1)?,
                    total: r.get(2)?,
                    max: r.get(3)?,
                    mapped: r.get(4)?,
                    mapped_value: r.get(5)?,
                    with_stack: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = Self {
            events,
            ..Self::default()
        };
        if matches!(run.collector, Collector::Heaptrack) {
            out.heap = Some(heap(db, limit)?);
        }
        if matches!(run.collector, Collector::Nsight) {
            out.gpu = Some(crate::nsight::Gpu::read(
                db,
                run.steps.first().copied(),
                metric,
                limit,
            )?);
        }
        if matches!(run.collector, Collector::Stat) {
            return Ok(out);
        }
        // A derived metric can have no corresponding raw event.
        if let Some(event) = out.events.iter().find(|e| e.metric == metric) {
            if matches!(run.collector, Collector::Ebpf) && metric.ends_with(".ns") {
                // One SQLite sort for all ranks. Keep incomplete observations in
                // the importer diagnostics, out of the latency distribution.
                out.durations = Some(db.query_row(
                    "WITH ranked AS (SELECT value,row_number() OVER (ORDER BY value) AS pos
                      FROM event WHERE kind=?1)
                     SELECT max(value) FILTER (WHERE pos=(?2*50+99)/100),
                            max(value) FILTER (WHERE pos=(?2*95+99)/100),
                            max(value) FILTER (WHERE pos=(?2*99+99)/100) FROM ranked",
                    params![metric, event.observations],
                    |r| {
                        Ok(Durations {
                            p50: r.get(0)?,
                            p95: r.get(1)?,
                            p99: r.get(2)?,
                        })
                    },
                )?);
            }
            if event.mapped > 0 {
                out.functions = db
                    .prepare(
                        "WITH by_line AS (
                        SELECT s.symbol,s.line,total(e.value) AS cost,count(*) AS n
                        FROM event e JOIN site s ON e.site=s.id
                        WHERE e.kind=? AND s.line IS NOT NULL GROUP BY s.symbol,s.line
                    ), ranked AS (
                        SELECT *,row_number() OVER (PARTITION BY symbol ORDER BY cost DESC,line) AS rank
                        FROM by_line)
                    SELECT symbol,total(cost) AS weight,sum(n),max(line) FILTER (WHERE rank=1)
                    FROM ranked GROUP BY symbol ORDER BY weight DESC,symbol LIMIT ?",
                    )?
                    .query_map(params![metric, limit], |r| {
                        Ok(FunctionCost {
                            symbol: r.get(0)?,
                            value: r.get(1)?,
                            count: r.get(2)?,
                            hottest_line: r.get(3)?,
                            other_runs: Vec::new(),
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?;
            }
            if event.with_stack > 0 {
                out.stacks = db
                    .prepare(
                        "SELECT s.frames,p.n,p.weight FROM stack s JOIN (
                    SELECT stack,count(*) AS n,total(value) AS weight FROM event
                    WHERE kind=? AND stack IS NOT NULL GROUP BY stack ORDER BY weight DESC,stack LIMIT ?
                ) p ON p.stack=s.id ORDER BY weight DESC,s.id",
                    )?
                    .query_map(params![metric, limit], |r| {
                        Ok(PathCost {
                            stack: r.get(0)?,
                            count: r.get(1)?,
                            value: r.get(2)?,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?;
            }
            if !matches!(run.collector, Collector::Heaptrack) {
                out.threads = db
                    .prepare(
                        "SELECT pid,tid,count(*),total(value) AS weight,max(value)
                    FROM event WHERE kind=? AND tid IS NOT NULL GROUP BY pid,tid ORDER BY weight DESC,pid,tid LIMIT ?",
                    )?
                    .query_map(params![metric, limit], |r| {
                        Ok(ThreadCost {
                            pid: r.get(0)?,
                            tid: r.get(1)?,
                            count: r.get(2)?,
                            value: r.get(3)?,
                            longest: r.get(4)?,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?;
            }
        }
        if matches!(run.collector, Collector::Perf) {
            out.branches = branches(db, limit)?;
            out.memory = db
                .prepare(
                    "SELECT s.line,m.data_src,count(*) AS n,count(DISTINCT e.addr)
                FROM memory m JOIN event e ON m.event=e.rowid LEFT JOIN site s ON s.id=e.site
                GROUP BY s.line,m.data_src ORDER BY n DESC,s.line,m.data_src LIMIT ?",
                )?
                .query_map([limit], |r| {
                    Ok(Memory {
                        line: r.get(0)?,
                        data_source: r.get::<_, Option<i64>>(1)?.map(address),
                        samples: r.get(2)?,
                        addresses: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
        }
        Ok(out)
    }
}

fn branches(db: &Connection, limit: usize) -> Result<Vec<Branch>> {
    // Earlier imports stored raw addresses only. Never resolve them against
    // the final process map, which could belong to a different module.
    let resolved: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('branch') WHERE name='source_site')",
        [],
        |r| r.get(0),
    )?;
    let (lines, joins) = if resolved {
        (
            "a.line,z.line",
            "LEFT JOIN site a ON b.source_site=a.id LEFT JOIN site z ON b.target_site=z.id",
        )
    } else {
        ("NULL,NULL", "")
    };
    let sql = format!(
        "SELECT e.pid,b.source,b.target,{lines},count(*) AS n,
          sum(b.flags & 1),sum((b.flags >> 1) & 1)
          FROM branch b JOIN event e ON b.event=e.rowid {joins}
          GROUP BY 1,2,3,4,5 ORDER BY n DESC,1,2,3 LIMIT ?"
    );
    Ok(db
        .prepare(&sql)?
        .query_map([limit], |r| {
            Ok(Branch {
                pid: r.get(0)?,
                source: address(r.get(1)?),
                target: address(r.get(2)?),
                source_line: r.get(3)?,
                target_line: r.get(4)?,
                observations: r.get(5)?,
                mispredicted: r.get(6)?,
                predicted: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

fn heap(db: &Connection, limit: usize) -> Result<Heap> {
    let value = |key: &str| {
        db.query_row(
            "SELECT CAST(value AS INTEGER) FROM metadata WHERE key=?",
            [key],
            |r| r.get::<_, u64>(0),
        )
    };
    let row = value("peak.row")?;
    let peak_time_ns =
        db.query_row("SELECT max(time_ns) FROM event WHERE rowid=?", [row], |r| {
            r.get(0)
        })?;
    let (allocations, allocated_bytes) = db.query_row(
        "SELECT count(*),coalesce(sum(value),0) FROM event WHERE kind='allocated.bytes'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // Use the same peak row across every site. Time markers alone cannot
    // distinguish allocations and frees in the same millisecond.
    let sites = db
        .prepare(
            "WITH deltas AS (
        SELECT rowid AS seq,site,value,kind='allocated.bytes' AS alloc,
        CASE kind WHEN 'allocated.bytes' THEN value ELSE -value END AS delta FROM event)
        SELECT s.symbol,s.line,sum(d.alloc),sum(d.value*d.alloc) AS allocated,
            sum(CASE WHEN d.seq<=? THEN d.delta ELSE 0 END) AS peak_live,sum(d.delta)
        FROM deltas d LEFT JOIN site s ON s.id=d.site GROUP BY s.symbol,s.line
        ORDER BY peak_live DESC,allocated DESC,s.symbol,s.line LIMIT ?",
        )?
        .query_map(params![row, limit], |r| {
            Ok(HeapSite {
                symbol: r.get(0)?,
                line: r.get(1)?,
                allocations: r.get(2)?,
                allocated_bytes: r.get(3)?,
                peak_live_bytes: r.get(4)?,
                final_live_bytes: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Heap {
        allocations,
        allocated_bytes,
        peak_bytes: value("peak.bytes")?,
        peak_time_ns,
        final_live_bytes: value("live.bytes")?,
        sites,
    })
}
