//! Desktop inspector. One serialized worker bounds expensive reads and writes.
mod analysis;
mod charts;
mod report;
use pliron_profile::library;
mod ui;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use analysis::{Content, Engine, Page, Selection, View};
use anyhow::{Context as _, Result};
use clap::Parser;
use gpui_kit::{
    component::input::{InputEvent, InputState},
    *,
};
use library::{Build, Library, Version};
use pliron_db::NodeId;
use pliron_inspect::render::cfg;

#[derive(Parser)]
#[command(about = "Inspect pliron snapshots and Crabbit traces in a native window")]
struct Args {
    /// A .plir, .ptx, .crt, .pldb, project, or trace folder
    path: Option<PathBuf>,
    /// Storage directory for imported IR, pass manifests and profiles
    #[arg(long)]
    library: Option<PathBuf>,
    /// Trusted pliron-lsp dialect project to build and run
    #[arg(long, conflicts_with = "engine")]
    dialects: Option<PathBuf>,
    /// Trusted compiled pliron-lsp engine executable
    #[arg(long)]
    engine: Option<PathBuf>,
    /// Initial zero-based pass ordinal. Analysis defaults to the GPU mapping step or last pass.
    #[arg(long)]
    step: Option<usize>,
    #[arg(long, value_enum, default_value = "text")]
    view: View,
}

struct Inspector {
    library: Arc<Mutex<Library>>,
    generation: Arc<AtomicUsize>,
    busy: Option<&'static str>,
    error: Option<String>,
    versions: Vec<Version>,
    build: Option<Arc<Build>>,
    watch: Option<Task<()>>,
    step: usize,
    engine: Option<Engine>,
    view: View,
    page: Option<Page>,
    function: usize,
    mode: &'static str,
    functions_open: bool,
    graph_scroll: ScrollHandle,
    scroll: UniformListScrollHandle,
    passes: UniformListScrollHandle,
    selected: Option<u32>,
    search: Entity<InputState>,
    hits: Vec<u32>,
    hit: usize,
    hunk: usize,
    tree: Vec<TreeRow>,
    font_size: f32,
    zoom: f32,
    start: f32,
    flame_path: Vec<usize>,
    sidebar: bool,
}

struct TreeRow {
    depth: usize,
    id: NodeId,
    open: bool,
    more: Option<pliron_db::ChildCursor>,
}

impl Inspector {
    fn new(args: Args, lib: Library, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Find text or :line"));
        cx.subscribe(&search, |this, _, event, cx| match event {
            InputEvent::PressEnter { shift, .. } => this.find(*shift, cx),
            InputEvent::Change => {
                this.hits.clear();
                cx.notify();
            }
            _ => {}
        })
        .detach();
        cx.observe_keystrokes(|this, event, window, cx| {
            let key = &event.keystroke;
            if key.modifiers.control || key.modifiers.platform {
                match key.key.as_str() {
                    "o" => this.prompt(key.modifiers.shift, false, cx),
                    "f" if this.view == View::Text => {
                        this.search.update(cx, |input, cx| input.focus(window, cx))
                    }
                    "b" => {
                        this.sidebar = !this.sidebar;
                        cx.notify();
                    }
                    _ => {}
                }
            } else if key.modifiers.alt
                && let Some(build) = &this.build
            {
                match key.key.as_str() {
                    "left" if this.step > 0 => this.select(this.step - 1, cx),
                    "right" if this.step + 1 < build.steps.len() => this.select(this.step + 1, cx),
                    _ => {}
                }
            }
        })
        .detach();
        let mut this = Self {
            versions: lib.versions.clone(),
            library: Arc::new(Mutex::new(lib)),
            generation: Default::default(),
            busy: None,
            error: None,
            build: None,
            watch: None,
            step: 0,
            engine: args
                .engine
                .map(Engine::Binary)
                .or_else(|| args.dialects.map(Engine::Project)),
            view: View::Versions,
            page: None,
            function: 0,
            mode: "code",
            functions_open: false,
            graph_scroll: Default::default(),
            scroll: Default::default(),
            passes: Default::default(),
            selected: None,
            search,
            hits: vec![],
            hit: 0,
            hunk: 0,
            tree: vec![],
            font_size: 13.,
            zoom: 1.,
            start: 0.,
            flame_path: vec![],
            sidebar: true,
        };
        if let Some(path) = args.path {
            let step = args.step.unwrap_or(if args.view == View::Analysis {
                usize::MAX
            } else {
                0
            });
            this.open(path, step, args.view, cx);
        }
        this
    }

    /// Ignore superseded requests before acquiring more IR, and again at publication.
    fn work<T: Send + 'static>(
        &mut self,
        label: &'static str,
        cx: &mut Context<Self>,
        task: impl FnOnce(&mut Library) -> Result<T> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        self.error = None;
        self.busy = Some(label);
        let library = self.library.clone();
        let generation = self.generation.clone();
        let ticket = generation.fetch_add(1, Ordering::Relaxed) + 1;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut lib = library.lock().unwrap_or_else(|e| e.into_inner());
                    if generation.load(Ordering::Relaxed) != ticket {
                        return None;
                    }
                    Some(task(&mut lib))
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation.load(Ordering::Relaxed) != ticket {
                    return;
                }
                this.busy = None;
                match result {
                    Some(Ok(value)) => done(this, value, cx),
                    Some(Err(error)) => this.error = Some(format!("{error:#}")),
                    None => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn attach(&mut self, cx: &mut Context<Self>) {
        let Some(build) = self.build.clone() else {
            return;
        };
        let prompt = |msg: &'static str| PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(msg.into()),
        };
        let first = cx.prompt_for_paths(prompt(
            "Select perf.data, .ebpf, .stat, Heaptrack or Nsight .ncu-rep / raw .csv",
        ));
        cx.spawn(async move |this, cx| {
            let result: Result<_> = async {
                let Some(recording) = first.await??.and_then(|mut p| p.pop()) else {
                    return Ok(None);
                };
                use pliron_profile::Collector;
                let collector = match recording.extension().and_then(|e| e.to_str()) {
                    Some("ebpf") => Collector::Ebpf,
                    Some("ncu-rep" | "csv") => Collector::Nsight,
                    Some("stat") => Collector::Stat,
                    Some("zst" | "gz" | "heaptrack") => Collector::Heaptrack,
                    Some("data") => Collector::Perf,
                    _ => anyhow::bail!(
                        "Expected .data, .ebpf, .stat, .heaptrack, .gz, .zst, .ncu-rep or raw .csv"
                    ),
                };
                let gpu = matches!(collector, Collector::Nsight);
                let second = cx.update(|cx| {
                    cx.prompt_for_paths(prompt(if gpu {
                        "Select the matching .cubin with PTX line info, or the host executable"
                    } else {
                        "Select the exact executable that ran"
                    }))
                });
                let Some(binary) = second.await??.and_then(|mut p| p.pop()) else {
                    return Ok(None);
                };
                let map = if gpu
                    && build.artifact.is_none()
                    && binary.extension().is_some_and(|s| s == "cubin")
                    && recording.extension().is_some_and(|s| s == "ncu-rep")
                {
                    let select = cx.update(|cx| {
                        cx.prompt_for_paths(prompt(
                            "Optional Crabbit .ptx.linemap.json — Cancel to skip",
                        ))
                    });
                    select.await??.and_then(|mut p| p.pop())
                } else {
                    None
                };
                Ok(Some((collector, recording, binary, map)))
            }
            .await;
            this.update(cx, |this, cx| {
                if !this.build.as_ref().is_some_and(|b| Arc::ptr_eq(b, &build)) {
                    return;
                }
                match result {
                    Ok(Some((collector, recording, binary, map))) => {
                        this.work(
                            "Attributing recording…",
                            cx,
                            move |lib| {
                                let run = lib.attach(
                                    &build,
                                    pliron_profile::Import {
                                        collector,
                                        recording: &recording,
                                        binary: &binary,
                                        map: map.as_deref(),
                                    },
                                )?;
                                let mut updated = (*build).clone();
                                updated.runs.push(run);
                                updated.select_run(Some(updated.runs.len() - 1));
                                Ok(updated)
                            },
                            move |this, build, cx| {
                                let gpu = matches!(collector, pliron_profile::Collector::Nsight);
                                this.step = build
                                    .run()
                                    .and_then(|r| r.steps.first())
                                    .copied()
                                    .unwrap_or_else(|| build.host_last());
                                this.build = Some(Arc::new(build));
                                this.selected = None;
                                this.change(if gpu { View::Analysis } else { View::Text }, cx);
                            },
                        );
                    }
                    Err(e) => {
                        this.error = Some(e.to_string());
                        cx.notify();
                    }
                    Ok(None) => {}
                }
            })
            .ok();
        })
        .detach();
    }

    fn cycle_profile(&mut self, metric: bool, cx: &mut Context<Self>) {
        let Some(build) = &mut self.build else { return };
        let build = Arc::make_mut(build);
        if metric {
            let Some(run) = build.run() else { return };
            let Some(i) = run.metrics.iter().position(|m| m == &build.metric) else {
                return;
            };
            build.metric = run.metrics[(i + 1) % run.metrics.len()].clone();
        } else {
            let index = build.selected_run.map_or(0, |i| i + 1);
            build.select_run(Some(index));
        }
        self.change(self.view, cx);
    }

    fn prompt(&mut self, folder: bool, dialects: bool, cx: &mut Context<Self>) {
        let prompt = if dialects {
            "Select trusted dialect project"
        } else if folder {
            "Open trace folder"
        } else {
            "Open IR or trace"
        };
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn(async move |this, cx| {
            let result = paths.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(Some(mut files))) if !files.is_empty() => {
                        let path = files.remove(0);
                        if dialects {
                            this.engine = Some(Engine::Project(path));
                            if this.build.is_some() && this.view != View::Versions {
                                this.reload(true, cx);
                            }
                        } else {
                            this.open(path, 0, View::Text, cx);
                        }
                    }
                    Ok(Err(e)) => this.error = Some(e.to_string()),
                    Err(e) => this.error = Some(e.to_string()),
                    _ => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open(&mut self, path: PathBuf, step: usize, view: View, cx: &mut Context<Self>) {
        self.work(
            "Opening artifacts…",
            cx,
            move |lib| {
                let archive = lib
                    .versions
                    .iter()
                    .any(|v| v.archive.as_ref() == Some(&path));
                let modified = path.metadata()?.modified().ok();
                let build = if path.is_dir() && !archive {
                    lib.discover(&path.canonicalize()?)?;
                    None
                } else {
                    Some(Arc::new(lib.load(&path)?))
                };
                Ok((build, lib.versions.clone(), modified))
            },
            move |this, (build, versions, modified), cx| {
                this.versions = versions;
                if let Some(build) = build {
                    this.step = if step == usize::MAX && view == View::Analysis {
                        build.analysis_step()
                    } else {
                        step.min(build.steps.len() - 1)
                    };
                    this.watch = if build.artifact.is_some()
                        && let Some(stamp) = modified
                    {
                        Some(Self::watch_artifact(build.source.clone(), stamp, cx))
                    } else {
                        None
                    };
                    this.build = Some(build);
                    this.function = 0;
                    this.page = None;
                    this.selected = None;
                    this.passes = Default::default();
                    this.change(view, cx);
                } else {
                    this.change(View::Versions, cx);
                }
            },
        );
    }

    // Retain only a path and a timestamp between polls. Dropping this task
    // cancels the watch when the user selects another compilation.
    fn watch_artifact(
        path: PathBuf,
        stamp: std::time::SystemTime,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
                let file = path.clone();
                let changed = cx
                    .background_spawn(async move {
                        file.metadata()
                            .and_then(|m| m.modified())
                            .is_ok_and(|modified| modified != stamp)
                    })
                    .await;
                if changed
                    && this
                        .update(cx, |this, cx| {
                            if this.busy.is_some() || this.view == View::Versions {
                                return false;
                            }
                            this.open(path.clone(), this.step, this.view, cx);
                            true
                        })
                        .unwrap_or(true)
                {
                    break;
                }
            }
        })
    }

    fn change(&mut self, view: View, cx: &mut Context<Self>) {
        self.functions_open = false;
        self.view = view;
        if view == View::Versions {
            self.generation.fetch_add(1, Ordering::Relaxed);
            self.busy = None;
            self.error = None;
            cx.notify();
            return;
        }
        if let Some(build) = &self.build {
            if view == View::Timeline
                && let Some(step) = build.measured
            {
                self.step = step;
                self.function = 0;
                self.selected = None;
            }
            self.reload(false, cx);
        }
    }

    fn select(&mut self, step: usize, cx: &mut Context<Self>) {
        self.step = step;
        self.function = 0;
        self.selected = None;
        self.change(
            match self.view {
                View::Timeline | View::Versions => View::Text,
                v => v,
            },
            cx,
        );
    }

    fn reload(&mut self, index: bool, cx: &mut Context<Self>) {
        self.load_window(index, None, cx);
    }

    fn load_window(&mut self, index: bool, window: Option<(u64, u64)>, cx: &mut Context<Self>) {
        let Some(build) = self.build.clone() else {
            return;
        };
        let request = Selection {
            build,
            step: self.step,
            view: self.view,
            function: self.function,
            mode: self.mode,
            engine: self.engine.clone(),
            index,
            window,
        };
        self.page = None;
        self.hits.clear();
        self.tree.clear();
        self.flame_path.clear();
        self.zoom = 1.;
        self.start = 0.;
        self.hunk = 0;
        self.scroll = Default::default();
        self.passes
            .scroll_to_item(self.step, ScrollStrategy::Nearest);
        self.work(
            if index {
                "Indexing pass…"
            } else {
                "Loading view…"
            },
            cx,
            move |lib| request.load(lib),
            |this, page, _| {
                if let Content::Tree = page.content
                    && let Some(id) = page.snapshot.summary().root_node()
                {
                    this.tree.push(TreeRow {
                        depth: 0,
                        id,
                        open: false,
                        more: None,
                    });
                }
                if let Content::Diff(ref diff) = page.content
                    && let Some(i) = diff.hunks.first()
                {
                    this.scroll.scroll_to_item(*i, ScrollStrategy::Center);
                }
                if this.view == View::Text
                    && let Some(n) = this.selected
                {
                    this.scroll
                        .scroll_to_item(n as usize - 1, ScrollStrategy::Center);
                }
                if let Content::Graph(graph) = &page.content {
                    this.graph_scroll = ScrollHandle::new();
                    if let Some(layout) = &graph.layout
                        && let Some(entry) = layout.nodes.iter().min_by(|a, b| a.y.total_cmp(&b.y))
                    {
                        let x = (entry.x + entry.width / 2. - 405.).max(0.);
                        this.graph_scroll.set_offset(point(px(-x), px(0.)));
                    }
                }
                this.page = Some(page);
                if !this.tree.is_empty() {
                    this.toggle(0);
                }
            },
        );
    }

    fn toggle(&mut self, i: usize) {
        let row = &self.tree[i];
        let depth = row.depth;
        if row.open {
            let count = self.tree[i + 1..]
                .iter()
                .take_while(|r| r.depth > depth)
                .count();
            self.tree.drain(i + 1..i + 1 + count);
            self.tree[i].open = false;
            return;
        }
        let Some(page) = &self.page else {
            return;
        };
        let (id, more) = (row.id, row.more);
        let children = page.snapshot.children_page(id, more, 256);
        match children {
            Ok((items, next)) => {
                let depth = if more.is_some() { depth } else { depth + 1 };
                let children = items
                    .into_iter()
                    .map(|id| TreeRow {
                        id,
                        open: false,
                        depth,
                        more: None,
                    })
                    .chain(next.map(|cursor| TreeRow {
                        id,
                        open: false,
                        depth,
                        more: Some(cursor),
                    }));
                let start = if more.is_some() {
                    i
                } else {
                    self.tree[i].open = true;
                    i + 1
                };
                self.tree.splice(start..i + 1, children);
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn reveal(&mut self, n: u32) {
        if n == 0 {
            return;
        }
        if let Some(page) = self.page.as_mut() {
            if n > page.snapshot.summary().lines {
                return;
            }
            if self.view != View::Text {
                self.view = View::Text;
                self.scroll = Default::default();
                page.content = Content::Text;
                self.functions_open = false;
            }
            self.selected = Some(n);
            self.scroll
                .scroll_to_item(n as usize - 1, ScrollStrategy::Center);
        }
    }

    fn find(&mut self, previous: bool, cx: &mut Context<Self>) {
        let Some(page) = &self.page else {
            return;
        };
        let query = self.search.read(cx).value().to_string();
        if query.is_empty() {
            return;
        }
        if let Some(n) = query.strip_prefix(':').and_then(|v| v.parse().ok()) {
            if (1..=page.snapshot.summary().lines).contains(&n) {
                self.error = None;
                self.reveal(n);
            } else {
                self.error = Some(format!("Line {n} is outside this snapshot"));
            }
        } else if !self.hits.is_empty() {
            self.hit = cycle(self.hit, self.hits.len(), previous);
            self.reveal(self.hits[self.hit]);
        } else {
            let snapshot = page.snapshot.clone();
            let expected = query.clone();
            self.work(
                "Searching…",
                cx,
                move |_| {
                    let mut hits = vec![];
                    for i in 1..=snapshot.summary().lines {
                        if snapshot.line(i)?.contains(&query) {
                            hits.push(i);
                        }
                    }
                    Ok(hits)
                },
                move |this, hits, cx| {
                    if this.search.read(cx).value().as_ref() != expected {
                        return;
                    }
                    if hits.is_empty() {
                        this.error = Some("No matching lines".into());
                        return;
                    }
                    this.hit = if previous { hits.len() - 1 } else { 0 };
                    this.reveal(hits[this.hit]);
                    this.hits = hits;
                },
            );
        }
        cx.notify();
    }
}

fn cycle(index: usize, count: usize, previous: bool) -> usize {
    if previous {
        (index + count - 1) % count
    } else {
        (index + 1) % count
    }
}

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some(cfg::LAYOUT_WORKER_FLAG) {
        cfg::layout_worker();
    }
    let mut args = Args::parse();
    let root = match args.library.take() {
        Some(root) => root,
        None => pliron_profile::library_path()?,
    };
    let library = Library::open(root.clone())
        .with_context(|| format!("Opening library {}", root.display()))?;
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            component::Theme::change(component::ThemeMode::Dark, None, cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit()
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1260.), px(780.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            };
            let open = gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title("pliron-inspect");
                cx.new(|cx| Inspector::new(args, library, window, cx))
            });
            cx.spawn(async move |cx| {
                if let Err(e) = open.await {
                    eprintln!("Opening window failed: {e:#}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
    Ok(())
}
