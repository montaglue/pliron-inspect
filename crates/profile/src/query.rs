//! Profile queries used by the native workspace.
use super::*;

pub struct Link {
    pub step: usize,
    pub line: u32,
    pub column: u32,
    pub rule: String,
    pub share: f64,
}
pub struct Activity {
    pub start: u64,
    pub end: u64,
    pub full: (u64, u64),
    pub bins: Vec<Bin>,
    pub leaders: Vec<(u32, f64)>,
}
#[derive(Default, Clone)]
pub struct Bin {
    pub total: f64,
    pub count: u64,
    pub line: Option<u32>,
}

impl Run {
    /// Return the previous and following pass links for the profiled lines.
    pub fn links(&self, step: usize) -> Result<HashMap<u32, Vec<Link>>> {
        let db = self.open()?;
        let mut stmt = db.prepare(
            "SELECT line,step-1,parent_line,parent_col,rule,share FROM origin WHERE step=?1
            UNION ALL SELECT parent_line,step,line,col,rule,share FROM origin WHERE step=?1+1",
        )?;
        let mut rows = stmt.query([step])?;
        let mut links = HashMap::<_, Vec<_>>::new();
        while let Some(row) = rows.next()? {
            links.entry(row.get(0)?).or_default().push(Link {
                step: row.get(1)?,
                line: row.get(2)?,
                column: row.get(3)?,
                rule: row.get(4)?,
                share: row.get(5)?,
            });
        }
        Ok(links)
    }

    /// Reduce a half-open window to display columns. Intervals are charged
    /// at their start. The link uses the largest mapped contribution in a bin.
    pub fn activity(
        &self,
        kind: &str,
        window: Option<(u64, u64)>,
        columns: usize,
    ) -> Result<Activity> {
        ensure!((1..=4096).contains(&columns), "invalid column count");
        let db = self.open()?;
        let (first, last): (Option<u64>, Option<u64>) = db.query_row(
            "SELECT (SELECT min(time_ns) FROM event WHERE kind=?1),
                    (SELECT max(time_ns) FROM event WHERE kind=?1)",
            [kind],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let full = (
            first.context("Select a recorded metric with timestamps")?,
            last.unwrap() + 1,
        );
        let (start, end) = window.unwrap_or(full);
        ensure!(
            start < end && start >= full.0 && end <= full.1,
            "invalid time range"
        );
        let mut bins = vec![Bin::default(); columns];
        let mut best = vec![0.; columns];
        let mut weights = BTreeMap::<u32, f64>::new();
        let mut stmt = db.prepare(
            "SELECT CAST((e.time_ns-?1)*1.0*?3/(?2-?1) AS INTEGER) AS bin,
            s.line,total(e.value),count(*) FROM event e LEFT JOIN site s ON s.id=e.site
            WHERE e.kind=?4 AND e.time_ns>=?1 AND e.time_ns<?2 GROUP BY bin,s.line",
        )?;
        let mut rows = stmt.query(params![start, end, columns, kind])?;
        while let Some(r) = rows.next()? {
            let i = r.get::<_, usize>(0)?.min(columns - 1);
            let weight: f64 = r.get(2)?;
            bins[i].total += weight;
            bins[i].count += r.get::<_, u64>(3)?;
            if let Some(line) = r.get(1)? {
                *weights.entry(line).or_default() += weight;
                if bins[i].line.is_none() || weight > best[i] {
                    best[i] = weight;
                    bins[i].line = Some(line);
                }
            }
        }
        let mut leaders: Vec<_> = weights.into_iter().collect();
        leaders.sort_by(|a, b| b.1.total_cmp(&a.1));
        leaders.truncate(6);
        Ok(Activity {
            leaders,
            start,
            end,
            full,
            bins,
        })
    }
}
