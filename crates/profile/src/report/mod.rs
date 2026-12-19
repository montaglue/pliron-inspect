//! Read-only inspection. The compiler supplies facts, while the inspector
//! interprets transformations, measurements and attribution coverage.
mod evidence;
mod structure;

pub use evidence::{
    Branch, Durations, EventSummary, Evidence, FunctionCost, Heap, HeapSite, Memory, PathCost,
    ThreadCost,
};
pub use structure::{Change, Size, Structure};

use crate::{Build, Collector, Library, Run};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::{collections::BTreeMap, path::PathBuf, sync::Mutex};

#[derive(Serialize)]
pub struct Report {
    pub compilation_sha256: String,
    pub step: usize,
    pub label: String,
    pub previous: Option<String>,
    pub structure: Structure,
    pub runtime: Option<Runtime>,
}

#[derive(Serialize)]
pub struct Runtime {
    pub run: usize,
    pub collector: Collector,
    pub analysis_version: u32,
    pub binary_sha256: String,
    pub recording_sha256: String,
    pub metric: String,
    pub evidence: Evidence,
    pub diagnostics: BTreeMap<String, u64>,
    pub stops: BTreeMap<String, String>,
    pub costs: Vec<StepCost>,
    pub decisions: Vec<Decision>,
    pub hotspots: Vec<Hotspot>,
}

#[derive(Clone, Serialize)]
pub struct Decision {
    /// Pass which introduced the attributed code. The owner is in step - 1.
    pub step: usize,
    pub label: String,
    pub rule: String,
    pub cycles: f64,
    pub owner_line: u32,
    pub owner_column: u32,
    pub owner_cycles: f64,
}

#[derive(Clone, Serialize)]
pub struct StepCost {
    pub step: usize,
    pub label: String,
    /// Absent for non-additive metrics such as executions.
    pub total: Option<f64>,
    pub components: BTreeMap<String, f64>,
    pub positions: u64,
}

#[derive(Serialize)]
pub struct Hotspot {
    pub line: u32,
    pub column: u32,
    pub source: String,
    pub value: f64,
    pub components: BTreeMap<String, f64>,
    pub other_runs: Vec<RelatedCost>,
}

#[derive(Clone, Serialize)]
pub struct RelatedCost {
    pub run: usize,
    pub collector: Collector,
    pub analysis_version: u32,
    pub recording_sha256: String,
    pub metrics: BTreeMap<String, f64>,
}

// The expensive query over the event stream is independent of the selected
// pass. Retain one bounded result while the user walks the pipeline.
struct Cached {
    dir: PathBuf,
    metric: String,
    peers: Vec<(usize, PathBuf)>,
    limit: usize,
    result: RunSummary,
}

#[derive(Clone)]
struct RunSummary {
    evidence: Evidence,
    costs: Vec<StepCost>,
    decisions: Vec<Decision>,
}
#[derive(Default)]
pub(crate) struct Cache(Mutex<Option<Cached>>);
fn peers<'a>(build: &'a Build, run: &'a Run) -> impl Iterator<Item = (usize, &'a Run)> {
    build.runs.iter().enumerate().filter(move |(i, other)| {
        Some(*i) != build.selected_run
            && other.compilation_sha256 == run.compilation_sha256
            && other.binary_sha256 == run.binary_sha256
    })
}

impl Cache {
    fn get(
        &self,
        build: &Build,
        run: &Run,
        db: &Connection,
        metric: &str,
        limit: usize,
    ) -> Result<RunSummary> {
        let matches = peers(build, run)
            .map(|(i, r)| (i, r.dir.clone()))
            .collect::<Vec<_>>();
        let mut cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = cache.as_ref()
            && last.dir == run.dir
            && last.peers == matches
            && last.metric == metric
            && last.limit == limit
        {
            return Ok(last.result.clone());
        }
        let mut evidence = Evidence::read(db, run, metric, limit)?;
        if !evidence.functions.is_empty() {
            for (i, other) in peers(build, run) {
                evidence.add_functions(i + 1, other)?;
            }
        }
        let result = RunSummary {
            evidence,
            costs: costs(db, build, metric)?,
            decisions: if metric == "cycles" {
                decisions(db, build)?
            } else {
                vec![]
            },
        };
        *cache = Some(Cached {
            dir: run.dir.clone(),
            peers: matches,
            metric: metric.into(),
            limit,
            result: result.clone(),
        });
        Ok(result)
    }
}

impl Library {
    /// A step is a pass occurrence. Two occurrences can reference one snapshot.
    pub fn analyze(&self, build: &Build, step: usize, limit: usize) -> Result<Report> {
        ensure!(step < build.steps.len(), "unknown step {step}");
        ensure!(
            (1..=100).contains(&limit),
            "report limit must be between 1 and 100"
        );
        let before = build.previous_step(step);
        let previous = before.map(|n| self.snapshot(build, n)).transpose()?;
        let current = self.snapshot(build, step)?;
        let structure = Structure::compare(previous.as_ref(), &current, limit)?;
        let runtime = if let (Some(index), Some(run)) = (build.selected_run, build.run()) {
            let db = run.open()?;
            let metric = &build.metric;
            let RunSummary {
                evidence,
                costs,
                decisions,
            } = self.report_cache.get(build, run, &db, metric, limit)?;
            let mut hotspots = hotspots(&db, &current, step, metric, limit)?;
            if !hotspots.is_empty() {
                for (i, other) in peers(build, run) {
                    if other.steps.contains(&step) {
                        add_related(&mut hotspots, step, i + 1, other)?;
                    }
                }
            }
            Some(Runtime {
                run: index + 1,
                collector: run.collector,
                analysis_version: run.analysis_version,
                binary_sha256: run.binary_sha256.clone(),
                recording_sha256: run.recording_sha256.clone(),
                metric: metric.clone(),
                evidence,
                diagnostics: run.diagnostics.clone(),
                stops: run.stops.clone(),
                costs,
                decisions,
                hotspots,
            })
        } else {
            None
        };
        Ok(Report {
            compilation_sha256: build.compilation_sha256.clone(),
            step,
            label: build.steps[step].label.clone(),
            previous: before.map(|n| build.steps[n].label.clone()),
            structure,
            runtime,
        })
    }
}

// Costs of synthetic machine code move out of "cycles" into decision
// buckets as we walk back. Include only known buckets, never an arbitrary
// perf event whose name happens to end in .cycles.
const FILTER: &str = "(metric=?1 OR (?1='cycles' AND metric IN
    ('regalloc.cycles','abi.cycles','frame.cycles','midend.cycles','unattributed.cycles')))";

fn costs(db: &Connection, build: &Build, metric: &str) -> Result<Vec<StepCost>> {
    let mut out = BTreeMap::new();
    let mut stmt = db.prepare(&format!(
        "WITH records AS (
             SELECT step,metric,value,
                    row_number() OVER (PARTITION BY step,line,col ORDER BY metric) AS ordinal
             FROM cost WHERE {FILTER})
         SELECT step,metric,total(value),count(*) FILTER (WHERE ordinal=1)
         FROM records GROUP BY step,metric"
    ))?;
    let mut rows = stmt.query([metric])?;
    while let Some(row) = rows.next()? {
        let n: usize = row.get(0)?;
        ensure!(n < build.steps.len(), "invalid recorded step {n}");
        let entry = out.entry(n).or_insert_with(|| StepCost {
            step: n,
            label: build.steps[n].label.clone(),
            components: BTreeMap::new(),
            positions: 0,
            total: (metric != "executions").then_some(0.),
        });
        if let Some(sum) = &mut entry.total {
            let value: f64 = row.get(2)?;
            *sum += value;
            entry.components.insert(row.get(1)?, value);
        }
        entry.positions += row.get::<_, u64>(3)?;
    }
    Ok(out.into_values().collect())
}

// Only direct cycles crossing a decision link change buckets here. Charging
// already-classified costs again would duplicate them at every earlier pass.
fn decisions(db: &Connection, build: &Build) -> Result<Vec<Decision>> {
    let mut stmt = db.prepare(
        "WITH owners AS (
             SELECT o.step,o.rule,o.parent_line,o.parent_col,total(c.value*o.share) AS weight
             FROM origin o JOIN cost c ON c.step=o.step AND c.line=o.line AND c.col=o.col
             WHERE c.metric='cycles' AND o.rule IN ('regalloc','abi','frame','midend','unattributed')
             GROUP BY o.step,o.rule,o.parent_line,o.parent_col
         ), ranked AS (
             SELECT *,total(weight) OVER (PARTITION BY step,rule) AS cycles,
                    row_number() OVER (PARTITION BY step,rule ORDER BY weight DESC,parent_line,parent_col) AS rank
             FROM owners)
         SELECT step,rule,parent_line,parent_col,weight,cycles FROM ranked
         WHERE rank=1 ORDER BY cycles DESC,step,rule",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = vec![];
    while let Some(row) = rows.next()? {
        let step: usize = row.get(0)?;
        ensure!(
            step > 0 && step < build.steps.len(),
            "invalid decision step {step}"
        );
        out.push(Decision {
            step,
            label: build.steps[step].label.clone(),
            rule: row.get(1)?,
            owner_line: row.get(2)?,
            owner_column: row.get(3)?,
            owner_cycles: row.get(4)?,
            cycles: row.get(5)?,
        });
    }
    Ok(out)
}

fn hotspots(
    db: &Connection,
    snapshot: &pliron_db::Snapshot,
    step: usize,
    metric: &str,
    limit: usize,
) -> Result<Vec<Hotspot>> {
    let mut stmt = db.prepare(&format!(
        "SELECT line,col,total(value) AS weight FROM cost
        WHERE step=?2 AND {FILTER} GROUP BY line,col ORDER BY weight DESC,line,col LIMIT ?3"
    ))?;
    let mut rows = stmt.query(params![metric, step, limit])?;
    let mut result = Vec::new();
    let mut detail = db.prepare(
        "SELECT metric,value FROM cost WHERE step=? AND line=? AND col=? ORDER BY metric",
    )?;
    while let Some(row) = rows.next()? {
        let line: u32 = row.get(0)?;
        let column: u32 = row.get(1)?;
        let text = snapshot.line(line)?;
        let source = text
            .chars()
            .skip(column.saturating_sub(1) as usize)
            .take(200)
            .collect::<String>()
            .trim()
            .to_owned();
        let components = detail
            .query_map(params![step, line, column], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        result.push(Hotspot {
            line,
            column,
            value: row.get(2)?,
            source,
            components,
            other_runs: vec![],
        });
    }
    Ok(result)
}

fn add_related(hotspots: &mut [Hotspot], step: usize, index: usize, run: &Run) -> Result<()> {
    let db = run.open()?;
    let mut q = db.prepare("SELECT metric,value FROM cost WHERE step=? AND line=? AND col=?")?;
    for hot in hotspots {
        let metrics: BTreeMap<String, f64> = q
            .query_map(params![step, hot.line, hot.column], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        if !metrics.is_empty() {
            hot.other_runs.push(RelatedCost {
                run: index,
                collector: run.collector,
                analysis_version: run.analysis_version,
                recording_sha256: run.recording_sha256.clone(),
                metrics,
            });
        }
    }
    Ok(())
}
