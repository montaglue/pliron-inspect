//! Compute on a worker. Ordinary browsing never constructs a complete Model.
use std::{
    fs::File,
    io::{BufWriter, Seek, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use pliron_db::{Snapshot, SourceSpan, model::Model};
use pliron_inspect::{
    history, lsp,
    render::{self, Ir, LspPosition, LspRange, flame, program::views, timeline},
};
use pliron_inspect_protocol::types::GraphDocument;
use serde_json::json;

use crate::library::{Build, Library};

#[derive(Clone)]
pub enum Engine {
    Binary(PathBuf),
    Project(PathBuf),
}

impl Engine {
    fn analyze(&self, text: &str) -> Result<File> {
        let mut output = tempfile::tempfile()?;
        match self {
            Self::Binary(path) => {
                let mut child = Command::new(path)
                    .stdin(Stdio::piped())
                    .stdout(output.try_clone()?)
                    .spawn()
                    .with_context(|| format!("Starting {}", path.display()))?;
                let send = (|| -> Result<()> {
                    let mut writer = BufWriter::new(child.stdin.take().unwrap());
                    writer.write_all(br#"{"id":1,"method":"analyze","params":{"text":"#)?;
                    serde_json::to_writer(&mut writer, text)?;
                    writeln!(
                        writer,
                        r#","text_hash":0,"verify":"off","want_model":true,"max_attr_len":1024}}}}"#
                    )?;
                    writer.flush()?;
                    Ok(())
                })();
                let status = child.wait()?;
                send?;
                ensure!(status.success(), "Dialect engine exited with {status}");
            }
            Self::Project(root) => {
                let root = root.canonicalize()?;
                let exe = lsp::find_pliron_lsp()
                    .context("Install pliron-lsp or select a compiled dialect engine")?;
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let model = runtime.block_on(async {
                    let server = lsp::Lsp::spawn(&exe, &root).await?;
                    let uri = server
                        .open(&root.join("target/pliron-inspect/native.plir"), text)
                        .await?;
                    ensure!(
                        server.wait_analysis(&uri, Duration::from_secs(120)).await,
                        "Timed out waiting for pliron-lsp"
                    );
                    server
                        .request("pliron/model", json!({"textDocument":{"uri":uri}}))
                        .await
                })?;
                let mut writer = BufWriter::new(&mut output);
                serde_json::to_writer(&mut writer, &model)?;
                writer.flush()?;
            }
        }
        output.rewind()?;
        Ok(output)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum View {
    Text,
    Diff,
    Program,
    Cfg,
    Tree,
    Flamegraph,
    Timeline,
    Analysis,
    Versions,
}

pub const TABS: [(View, &str); 9] = [
    (View::Text, "Text"),
    (View::Diff, "IR Diff"),
    (View::Program, "High-level"),
    (View::Cfg, "CFG"),
    (View::Tree, "Tree"),
    (View::Flamegraph, "Flamegraph"),
    (View::Timeline, "Timeline"),
    (View::Analysis, "Analysis"),
    (View::Versions, "Versions"),
];

pub struct Selection {
    pub build: Arc<Build>,
    pub step: usize,
    pub view: View,
    pub function: usize,
    pub mode: &'static str,
    pub engine: Option<Engine>,
    pub index: bool,
    pub window: Option<(u64, u64)>,
}

pub struct Page {
    pub snapshot: Arc<Snapshot>,
    pub profile: flame::LineProfile,
    pub metric: String,
    pub links: std::collections::HashMap<u32, Vec<pliron_profile::query::Link>>,
    pub functions: Vec<views::FunctionEntry>,
    pub content: Content,
}

pub enum Content {
    Text,
    Diff(Box<Diff>),
    Program {
        lines: Vec<(String, Vec<u32>)>,
        note: Option<String>,
    },
    Graph(Arc<GraphDocument>),
    Tree,
    Flame(flame::FlameGraph),
    Timeline(TimeChart),
    Activity(pliron_profile::query::Activity),
    Analysis(Box<pliron_profile::report::Report>),
    Message(String),
}

fn source(s: &Snapshot) -> Result<String> {
    s.text(SourceSpan {
        start: 0,
        end: s.summary().bytes,
    })
}

impl Selection {
    fn indexed(&self, lib: &Library, n: usize) -> Result<Snapshot> {
        let snapshot = lib.snapshot(&self.build, n)?;
        if snapshot.summary().ops != 0 {
            return Ok(snapshot);
        }
        ensure!(
            !self.build.read_only(),
            "This database contains only source text for this snapshot. Open its original file to add an index."
        );
        let engine=self.engine.as_ref().context(
            "Choose a trusted dialect project with Dialects to index this pass, or launch with --engine PATH."
        )?;
        let model = engine.analyze(&source(&snapshot)?)?;
        lib.index(&self.build, snapshot.id(), model)
            .context("Could not index this pass with the selected dialects")
    }

    pub fn load(&self, lib: &Library) -> Result<Page> {
        let snapshot = lib.snapshot(&self.build, self.step)?;
        let report = self.view == View::Analysis;
        let profile = if report {
            Default::default()
        } else {
            self.build.profile(self.step)?
        };
        let mut page = Page {
            snapshot: Arc::new(snapshot),
            profile,
            metric: self.build.metric.clone(),
            links: if report {
                Default::default()
            } else {
                self.build
                    .run()
                    .map(|r| r.links(self.step))
                    .transpose()?
                    .unwrap_or_default()
            },
            functions: vec![],
            content: Content::Text,
        };
        page.content = self
            .content(lib, &mut page)
            .unwrap_or_else(|e| Content::Message(format!("{e:#}")));
        Ok(page)
    }

    fn content(&self, lib: &Library, page: &mut Page) -> Result<Content> {
        match self.view {
            View::Analysis => {
                return Ok(Content::Analysis(Box::new(lib.analyze(
                    &self.build,
                    self.step,
                    8,
                )?)));
            }
            View::Text | View::Versions if !self.index => return Ok(Content::Text),
            View::Diff => {
                ensure!(
                    self.build.previous_step(self.step).is_some(),
                    "Select a later pass to compare it with its predecessor."
                );
                let old = lib.snapshot(&self.build, self.step - 1)?;
                return Ok(Content::Diff(Box::new(Diff::new(old, &page.snapshot)?)));
            }
            View::Flamegraph => ensure!(
                !page.profile.is_empty(),
                "No profile for this pass. Attach a recording and choose a profiled pass."
            ),
            View::Timeline if let Some(run) = self.build.run() => {
                ensure!(
                    !matches!(run.collector, pliron_profile::Collector::Nsight),
                    "Nsight Compute records launch measurements without a shared timeline. Open Analysis for kernel durations and samples."
                );
                return Ok(Content::Activity(run.activity(
                    &page.metric,
                    self.window,
                    192,
                )?));
            }
            View::Timeline => ensure!(
                self.build.measured == Some(self.step),
                "This version has no timeline. Open a trace with recorded samples."
            ),
            _ => {}
        }
        if page.snapshot.summary().ops == 0 {
            page.snapshot = Arc::new(self.indexed(lib, self.step)?);
        }
        if self.view == View::Tree {
            return Ok(Content::Tree);
        }
        if self.view == View::Text {
            return Ok(Content::Text);
        }
        let ir = materialize(&page.snapshot)?;
        match self.view {
            View::Program | View::Cfg => {
                let funcs = render::program::functions(&ir);
                let func = funcs
                    .get(self.function)
                    .context("No function with a body in this snapshot.")?;
                if self.view == View::Cfg {
                    page.functions = views::function_entries(&ir, &funcs);
                    let doc = render::cfg::cfg_document(
                        &ir,
                        "current",
                        Some(&format!("@{}", func.symbol)),
                    );
                    let graph = doc.graph.context("Could not build a control flow graph")?;
                    return Ok(Content::Graph(Arc::new(graph)));
                }
                let before =
                    if self.mode == "changes" && self.build.previous_step(self.step).is_some() {
                        Some(materialize(&self.indexed(lib, self.step - 1)?)?)
                    } else {
                        None
                    };
                let view = views::view(self.mode, &ir, Some(&func.symbol), before.as_ref());
                page.functions = view.functions;
                let mut info = view.lines.into_iter();
                let lines = view
                    .text
                    .lines()
                    .map(|line| (line.to_owned(), info.next().unwrap_or_default().ir))
                    .collect();
                Ok(Content::Program {
                    lines,
                    note: view.note,
                })
            }
            View::Flamegraph => {
                if page.metric == "cycles" {
                    return Ok(Content::Flame(flame::flamegraph(&ir, &page.profile)));
                }
                ensure!(
                    page.metric != "executions",
                    "Block execution estimates are not additive."
                );
                // Reuse the flame layout with only this additive metric as weight.
                let weights = page
                    .profile
                    .iter()
                    .filter_map(|(&line, values)| {
                        let value = values.get(&page.metric)?;
                        Some((line, [("cycles".into(), *value)].into()))
                    })
                    .collect();
                Ok(Content::Flame(flame::flamegraph(&ir, &weights)))
            }
            View::Timeline => {
                let samples = self.build.samples()?;
                ensure!(!samples.time.is_empty(), "No recorded samples.");
                let data = timeline::timeline(
                    &ir,
                    &timeline::Samples {
                        time: &samples.time,
                        line: &samples.line,
                    },
                );
                Ok(Content::Timeline(TimeChart::new(data)))
            }
            _ => Ok(Content::Text),
        }
    }
}

/// The shared web analyses expect a whole model and LSP positions. Drop it
/// immediately after building the requested document.
fn materialize(s: &Snapshot) -> Result<Ir> {
    let summary = s.summary();
    let text = source(s)?;
    let starts: Vec<_> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let pos = |offset: u64| {
        let i = offset as usize;
        let line = starts.partition_point(|&x| x <= i) - 1;
        LspPosition {
            line: line as u32,
            character: text[starts[line]..i].encode_utf16().count() as u32,
        }
    };
    let mut ranges = Vec::with_capacity(summary.ops as usize);
    for i in 0..summary.ops {
        ranges.push(s.operation_span(i)?.map(|span| LspRange {
            start: pos(span.start),
            end: pos(span.end),
        }));
    }
    let model = Model {
        root: summary.root,
        ops: (0..summary.ops).map(|i| s.op(i)).collect::<Result<_>>()?,
        regions: (0..summary.regions)
            .map(|i| s.region(i))
            .collect::<Result<_>>()?,
        blocks: (0..summary.blocks)
            .map(|i| s.block(i))
            .collect::<Result<_>>()?,
        values: (0..summary.values)
            .map(|i| s.value(i))
            .collect::<Result<_>>()?,
    };
    Ok(Ir::new(Arc::new(text), model, ranges))
}

pub struct Diff {
    pub old: Snapshot,
    pub rows: Vec<DiffRow>,
    pub hunks: Vec<usize>,
    pub inner: std::collections::HashMap<usize, [[u32; 2]; 2]>,
}

#[derive(Debug, PartialEq)]
pub struct DiffRow {
    pub left: Option<u32>,
    pub right: Option<u32>,
    pub changed: bool,
}

impl Diff {
    fn new(old: Snapshot, current: &Snapshot) -> Result<Self> {
        let a = source(&old)?;
        let b = source(current)?;
        let step = history::compute(&[&a, &b]).pop().unwrap();
        let mut rows = vec![];
        let mut hunks = vec![];
        let mut inner = std::collections::HashMap::new();
        let (mut left, mut right) = (1, 1);
        for h in step.hunks {
            while left < h.original[0] {
                rows.push(DiffRow {
                    left: Some(left),
                    right: Some(right),
                    changed: false,
                });
                left += 1;
                right += 1;
            }
            hunks.push(rows.len());
            // Align matched operations explicitly. Unmatched ranges occupy separate cells.
            let mut changes = h.inner.into_iter();
            for [a, b] in h.pairs.into_iter().chain([[h.original[1], h.modified[1]]]) {
                while left < a || right < b {
                    rows.push(DiffRow {
                        left: (left < a).then_some(left),
                        right: (right < b).then_some(right),
                        changed: true,
                    });
                    left += u32::from(left < a);
                    right += u32::from(right < b);
                }
                if left < h.original[1] && right < h.modified[1] {
                    if let Some([_, a, b, _, c, d]) = changes.next() {
                        inner.insert(rows.len(), [[a, b], [c, d]]);
                    }
                    rows.push(DiffRow {
                        left: Some(left),
                        right: Some(right),
                        changed: true,
                    });
                    left += 1;
                    right += 1;
                }
            }
        }
        while left <= old.summary().lines && right <= current.summary().lines {
            rows.push(DiffRow {
                left: Some(left),
                right: Some(right),
                changed: false,
            });
            left += 1;
            right += 1;
        }
        Ok(Self {
            old,
            rows,
            hunks,
            inner,
        })
    }
}

/// Zone end times are monotonic within one lane, even though lanes interleave.
pub struct TimeChart {
    pub data: timeline::Timeline,
    by_lane: Vec<Vec<usize>>,
}

impl TimeChart {
    pub fn new(data: timeline::Timeline) -> Self {
        let mut by_lane = vec![vec![]; data.lanes as usize];
        for (i, &lane) in data.zones.lane.iter().enumerate() {
            by_lane[lane as usize].push(i);
        }
        Self { data, by_lane }
    }

    /// Sample the midpoint of each display column. Merge adjacent equal places.
    pub fn intervals(&self, lane: usize, start: f32, width: f32) -> Vec<(usize, f32, f32)> {
        const BINS: usize = 240;
        let zones = &self.data.zones;
        let indices = &self.by_lane[lane];
        let mut runs = vec![];
        let mut previous = None;
        let mut left = 0;
        for i in 0..=BINS {
            let fraction = start as f64 + width as f64 * (i as f64 + 0.5) / BINS as f64;
            let time = (fraction * self.data.duration as f64) as u64;
            let place = if i == BINS {
                None
            } else {
                let j = indices.partition_point(|&idx| zones.end[idx] <= time);
                indices
                    .get(j)
                    .filter(|&&idx| zones.start[idx] <= time)
                    .map(|&idx| zones.place[idx] as usize)
            };
            if place != previous {
                if let Some(id) = previous {
                    runs.push((
                        id,
                        left as f32 / BINS as f32,
                        (i - left) as f32 / BINS as f32,
                    ));
                }
                left = i;
                previous = place;
            }
        }
        runs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pliron_db::Database;

    #[test]
    fn aligned_rows_cover_both_sources_in_order() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Database::open(tmp.path().join("diff.pldb"))?;
        let snap = |s: &str| db.snapshot(db.import_source(s.as_bytes())?);
        for (a, b) in [
            ("a\nb\nc", "b\nd\ne\nc"),
            ("one", "one"),
            ("x\ny", "x"),
            ("aaa\nbbb", "ccc\nddd\neee"),
        ] {
            let before = snap(a)?;
            let after = snap(b)?;
            let d = Diff::new(before, &after)?;
            assert_eq!(d.hunks.is_empty(), a == b);
            assert!(
                d.rows
                    .iter()
                    .filter_map(|r| r.left)
                    .eq(1..=d.old.summary().lines)
            );
            assert!(
                d.rows
                    .iter()
                    .filter_map(|r| r.right)
                    .eq(1..=after.summary().lines)
            );
            for r in d.rows.iter().filter(|r| !r.changed) {
                assert_eq!(
                    d.old.line(r.left.unwrap())?.trim_end(),
                    after.line(r.right.unwrap())?.trim_end()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn time_windows_respect_lane_gaps_and_zoom() {
        let chart = TimeChart::new(timeline::Timeline {
            duration: 100,
            samples: 3,
            lanes: 2,
            places: vec![],
            zones: timeline::Zones {
                lane: vec![1, 0, 0],
                start: vec![25, 0, 50],
                end: vec![50, 50, 100],
                place: vec![2, 0, 1],
                samples: vec![1; 3],
            },
        });
        assert_eq!(chart.intervals(0, 0., 1.), [(0, 0., 0.5), (1, 0.5, 0.5)]);
        assert_eq!(chart.intervals(1, 0., 1.), [(2, 0.25, 0.25)]);
        assert_eq!(chart.intervals(0, 0.5, 0.25), [(1, 0., 1.)]);
        assert!(chart.intervals(1, 0.5, 0.25).is_empty());
    }
}
