use super::*;
use crate::{analysis::TABS, library::filename};
use gpui_kit::{
    component::{Sizable, input::Input},
    prelude::*,
};
use pliron_db::{NodeKind, Snapshot, model::ValueDef};

pub const BG: u32 = 0x10151d;
pub const PANEL: u32 = 0x161d27;
pub const EDGE: u32 = 0x293443;
pub const DIM: u32 = 0x92a3b8;
pub const FG: u32 = 0xd9e3ee;
pub const MINT: u32 = 0x69dfc3;
const ACTIVE: u32 = 0x1b3b3d;
const HOT: u32 = 0xffb778;
const MONO: &str = "DejaVu Sans Mono";
type Cx<'a> = Context<'a, Inspector>;

pub fn row() -> Div {
    div().flex().flex_row().items_center()
}
pub fn col() -> Div {
    div().flex().flex_col().min_h_0().min_w_0()
}
fn spacer() -> Div {
    div().flex_1()
}
pub fn muted(label: impl Into<SharedString>) -> Div {
    div().text_color(rgb(DIM)).child(label.into())
}
pub fn bar() -> Div {
    row()
        .h(px(43.))
        .flex_shrink_0()
        .px_3()
        .gap_1()
        .border_b_1()
        .border_color(rgb(EDGE))
        .bg(rgb(PANEL))
}

pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    cx: &Cx,
    f: impl Fn(&mut Inspector, &mut Cx) + 'static,
) -> Stateful<Div> {
    row()
        .id(id)
        .cursor_pointer()
        .flex_shrink_0()
        .justify_center()
        .rounded_md()
        .px_2()
        .h(px(27.))
        .text_color(rgb(if active { MINT } else { FG }))
        .when(active, |d| d.bg(rgb(ACTIVE)))
        .hover(|d| d.bg(rgb(EDGE)))
        .child(label.into())
        .on_click(cx.listener(move |s, _, _, cx| {
            f(s, cx);
            cx.notify();
        }))
}

pub fn message(text: impl Into<SharedString>) -> Div {
    col().flex_1().p_6().justify_center().items_center().child(
        div()
            .max_w(px(580.))
            .text_color(rgb(DIM))
            .child(text.into()),
    )
}

impl Render for Inspector {
    fn render(&mut self, _: &mut Window, cx: &mut Cx) -> impl IntoElement {
        let mut top = bar()
            .h(px(51.))
            .px_4()
            .gap_2()
            .child(
                button("sidebar", "P", true, cx, |s, _| s.sidebar = !s.sidebar)
                    .font_weight(FontWeight::BOLD)
                    .bg(rgb(MINT))
                    .text_color(rgb(BG))
                    .w(px(27.)),
            )
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("pliron-inspect"),
            )
            .child(muted("/").mx_2());
        top = if let Some(build) = &self.build {
            top.child(div().truncate().child(build.name.clone()))
                .when(build.name != filename(&build.source), |d| {
                    d.child(muted(filename(&build.source)).truncate())
                })
        } else {
            top.child(muted("Library"))
        };
        top = top
            .child(spacer())
            .child(button(
                "dialects",
                match self.engine {
                    Some(Engine::Binary(_)) => "Engine selected",
                    Some(Engine::Project(_)) => "Dialect project",
                    None => "Dialects",
                },
                false,
                cx,
                |s, cx| s.prompt(true, true, cx),
            ))
            .child(button("folder", "Open folder", false, cx, |s, cx| {
                s.prompt(true, false, cx)
            }))
            .child(
                button("open", "Open file", true, cx, |s, cx| {
                    s.prompt(false, false, cx)
                })
                .px_3(),
            );
        let mut body = row().items_stretch().min_h_0().flex_1();
        if self.sidebar && self.build.is_some() {
            body = body.child(self.sidebar(cx));
        }
        let mut center = col().flex_1().overflow_hidden();
        if self.build.is_some() {
            if let Some(build) = &self.build
                && self.view != View::Versions
            {
                let mut controls = bar().gap_2().child(button(
                    "attach",
                    "Attach recording",
                    false,
                    cx,
                    |s, cx| s.attach(cx),
                ));
                if !build.runs.is_empty() {
                    let label = if let Some(i) = build.selected_run {
                        format!(
                            "{:?}   {} / {}  ›",
                            build.runs[i].collector,
                            i + 1,
                            build.runs.len()
                        )
                    } else {
                        "Original   ›".into()
                    };
                    controls = controls.child(button("run", label, true, cx, |s, cx| {
                        s.cycle_profile(false, cx)
                    }));
                }
                if let Some(run) = build.run() {
                    controls = controls.child(button(
                        "metric",
                        format!("{}  ›", build.metric),
                        true,
                        cx,
                        |s, cx| s.cycle_profile(true, cx),
                    ));
                    if let Some(total) = run.totals.get(&build.metric) {
                        controls = controls.child(muted(format!("Run total  {total:.1}")));
                    }
                    controls = controls.child(spacer()).child(muted(format!(
                        "{}/{} events mapped",
                        run.mapped, run.events
                    )));
                }
                center = center.child(controls);
            }
            let tabs = row()
                .h(px(42.))
                .flex_shrink_0()
                .px_2()
                .gap_1()
                .border_b_1()
                .border_color(rgb(EDGE));
            center = center.child(tabs.id("views").overflow_x_scroll().children(
                TABS.into_iter().map(|(view, label)| {
                    let active = self.view == view;
                    button(label, label, active, cx, move |s, cx| s.change(view, cx))
                        .h_full()
                        .rounded_none()
                        .bg(rgb(BG))
                        .border_b_2()
                        .px_3()
                        .border_color(rgb(if active { MINT } else { BG }))
                        .text_color(rgb(if active { MINT } else { DIM }))
                }),
            ));
        }
        if let Some(error) = &self.error {
            center = center.child(
                row()
                    .p_2()
                    .bg(rgb(0x442931))
                    .text_color(rgb(0xffb0ac))
                    .child(div().flex_1().child(error.clone()))
                    .child(button("close", "Dismiss", false, cx, |s, _| s.error = None)),
            );
        }
        center = center.child(if self.view == View::Versions {
            self.versions_view(cx)
        } else if let Some(page) = &self.page {
            match &page.content {
                Content::Text => self.text_view(page, cx),
                Content::Analysis(report) => self.report_view(report, cx),
                Content::Tree => self.tree_view(cx),
                Content::Diff(diff) => self.diff_view(diff, cx),
                Content::Program { lines, note } => {
                    self.program_view(lines.len(), note.as_deref(), cx)
                }
                Content::Graph(graph) => self.graph_view(graph, cx),
                Content::Flame(graph) => self.flame_view(graph, cx),
                Content::Activity(activity) => self.activity_view(activity, &page.metric, cx),
                Content::Timeline(timeline) => self.timeline_view(timeline, cx),
                Content::Message(msg) => message(msg.clone()),
            }
        } else {
            message(self.busy.unwrap_or("Select a pass or open another file."))
        });
        let mut status = row()
            .px_3()
            .gap_4()
            .h(px(27.))
            .flex_shrink_0()
            .text_size(px(12.))
            .bg(rgb(PANEL))
            .border_t_1()
            .border_color(rgb(EDGE))
            .child(
                div()
                    .text_color(rgb(MINT))
                    .child(self.busy.unwrap_or("pliron-db")),
            );
        if let Some(page) = &self.page {
            let info = page.snapshot.summary();
            status = status
                .child(muted(format!("{} lines", info.lines)))
                .child(muted(if info.ops == 0 {
                    "Source only".into()
                } else {
                    format!(
                        "{} operations     {} blocks     {} values",
                        info.ops, info.blocks, info.values
                    )
                }))
                .child(spacer())
                .child(muted(format!(
                    "Snapshot {}    ·    {:.1} KiB",
                    page.snapshot.id().0,
                    info.bytes as f64 / 1024.
                )));
        }
        col()
            .size_full()
            .text_size(px(13.))
            .text_color(rgb(FG))
            .bg(rgb(BG))
            .child(top)
            .child(body.child(center))
            .child(status)
    }
}

impl Inspector {
    fn sidebar(&self, cx: &mut Cx) -> Div {
        let build = self.build.as_ref().unwrap();
        let head = bar()
            .gap_2()
            .child(
                muted("PIPELINE")
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(muted(build.steps.len().to_string()))
            .child(spacer())
            .child(
                button("prev", "‹", false, cx, |s, cx| {
                    s.select(s.step.saturating_sub(1), cx)
                })
                .text_size(px(20.)),
            )
            .child(
                button("next", "›", false, cx, |s, cx| {
                    s.select(
                        (s.step + 1).min(s.build.as_ref().unwrap().steps.len() - 1),
                        cx,
                    )
                })
                .text_size(px(20.)),
            );
        let list = uniform_list(
            "passes",
            build.steps.len(),
            cx.processor(|s, range: std::ops::Range<usize>, _, cx| {
                let build = s.build.as_ref().unwrap();
                range
                    .map(|i| {
                        let step = &build.steps[i];
                        let active = s.step == i;
                        let same =
                            build.previous_step(i).is_some() && build.steps[i - 1].id == step.id;
                        row()
                            .id(i)
                            .w_full()
                            .h(px(32.))
                            .pl_2()
                            .pr_3()
                            .gap_2()
                            .cursor_pointer()
                            .border_l_2()
                            .border_color(rgb(if active { MINT } else { PANEL }))
                            .when(active, |d| d.bg(rgb(ACTIVE)))
                            .hover(|d| d.bg(rgb(EDGE)))
                            .child(
                                muted(format!("{i:02}"))
                                    .font_family(MONO)
                                    .text_size(px(11.)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .text_color(rgb(if active {
                                        MINT
                                    } else if same {
                                        DIM
                                    } else {
                                        FG
                                    }))
                                    .child(
                                        if i >= build.host_len() && Some(i) != build.ptx_step() {
                                            format!("GPU · {}", step.label)
                                        } else {
                                            step.label.clone()
                                        },
                                    ),
                            )
                            .when(step.profiled, |d| {
                                d.child(div().text_color(rgb(HOT)).child("•"))
                            })
                            .child(muted(step.lines.to_string()).text_size(px(11.)))
                            .on_click(cx.listener(move |s, _, _, cx| s.select(i, cx)))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.passes)
        .flex_1();
        col()
            .w(px(254.))
            .flex_shrink_0()
            .bg(rgb(PANEL))
            .border_r_1()
            .border_color(rgb(EDGE))
            .child(head)
            .child(list)
            .child(
                muted(build.target.clone())
                    .p_3()
                    .truncate()
                    .text_size(px(11.)),
            )
    }

    fn versions_view(&self, cx: &mut Cx) -> Div {
        if self.versions.is_empty() {
            return col().flex_1().justify_center().items_center().child(col().w(px(510.)).gap_4()
                .child(div().text_color(rgb(MINT)).font_weight(FontWeight::SEMIBOLD).child("PLIRON   /   LOCAL LIBRARY"))
                .child(div().text_size(px(29.)).font_weight(FontWeight::SEMIBOLD).child("Inspect a compilation"))
                .child(muted("Open a Crabbit trace (.crt), textual IR (.plir), or a pliron-db archive (.pldb). To browse multiple builds, choose a project or its .crabbit-traces folder."))
                .child(row().gap_2().child(button("choose-file","Open file",true,cx,|s,cx|s.prompt(false,false,cx)).h(px(36.)).px_4())
                    .child(button("choose-folder","Browse folder",false,cx,|s,cx|s.prompt(true,false,cx)).h(px(36.)).px_4().bg(rgb(EDGE)))));
        }
        let list = uniform_list(
            "versions",
            self.versions.len(),
            cx.processor(|s, range: std::ops::Range<usize>, _, cx| {
                range
                    .map(|i| {
                        let v = &s.versions[i];
                        let path = v.archive.clone().unwrap_or_else(|| v.source.clone());
                        row()
                            .id(i)
                            .w_full()
                            .h(px(60.))
                            .px_4()
                            .gap_4()
                            .border_b_1()
                            .border_color(rgb(EDGE))
                            .cursor_pointer()
                            .hover(|d| d.bg(rgb(PANEL)))
                            .child(
                                col()
                                    .flex_1()
                                    .child(div().truncate().child(v.name.clone()))
                                    .child(muted(filename(&v.source)).truncate()),
                            )
                            .child(muted(v.detail.clone()).truncate())
                            .child(div().w(px(70.)).text_color(rgb(MINT)).child(
                                if v.archive.is_some() {
                                    "Saved"
                                } else {
                                    "Open  ›"
                                },
                            ))
                            .on_click(cx.listener(move |s, _, _, cx| {
                                s.open(path.clone(), 0, View::Text, cx)
                            }))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1();
        col()
            .flex_1()
            .p_4()
            .child(
                bar()
                    .child(format!("Versions   ·   {}", self.versions.len()))
                    .child(spacer())
                    .child(muted("Newest first")),
            )
            .child(list)
    }

    fn text_view(&self, page: &Page, cx: &mut Cx) -> Div {
        let mut tools = bar()
            .child(
                div()
                    .w(px(220.))
                    .child(Input::new(&self.search).small().cleanable(true)),
            )
            .child(button("find", "Find", false, cx, |s, cx| s.find(false, cx)));
        if !self.hits.is_empty() {
            tools = tools
                .child(muted(format!("{} / {}", self.hit + 1, self.hits.len())))
                .child(button("prev-hit", "↑", false, cx, |s, cx| {
                    s.find(true, cx)
                }))
                .child(button("next-hit", "↓", false, cx, |s, cx| {
                    s.find(false, cx)
                }));
        }
        tools = tools.child(spacer());
        if page.snapshot.summary().ops == 0 && self.build.as_ref().is_some_and(|b| !b.read_only()) {
            tools = tools.child(button("index", "Index pass", true, cx, |s, cx| {
                if s.engine.is_none() {
                    s.prompt(true, true, cx);
                } else {
                    s.reload(true, cx);
                }
            }));
        }
        if self.selected.is_some() {
            tools = tools.child(button("copy", "Copy line", false, cx, |s, cx| {
                if let (Some(page), Some(n)) = (&s.page, s.selected)
                    && let Ok(line) = page.snapshot.line(n)
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(line));
                }
            }));
        }
        tools = tools
            .child(button("smaller", "−", false, cx, |s, _| {
                s.font_size = (s.font_size - 1.).max(9.)
            }))
            .child(muted(format!("{:.0} px", self.font_size)))
            .child(button("larger", "+", false, cx, |s, _| {
                s.font_size = (s.font_size + 1.).min(24.)
            }));
        let rows = uniform_list(
            "source",
            page.snapshot.summary().lines as usize,
            cx.processor(|s, range: std::ops::Range<usize>, _, cx| {
                let page = s.page.as_ref().unwrap();
                range
                    .map(|i| {
                        let n = i as u32 + 1;
                        let selected = s.selected == Some(n);
                        let hit = s.hits.binary_search(&n).is_ok();
                        let text = line(&page.snapshot, n);
                        let h = px(s.font_size + 8.);
                        row()
                            .id(i)
                            .cursor_pointer()
                            .h(h)
                            .line_height(h)
                            .text_size(px(s.font_size))
                            .font_family(MONO)
                            .min_w(px(3200.))
                            .whitespace_nowrap()
                            .when(hit, |d| d.bg(rgb(0x3b3221)))
                            .when(selected, |d| d.bg(rgb(ACTIVE)))
                            .hover(|d| d.bg(rgb(EDGE)))
                            .child(
                                muted(format!("{n:>6}"))
                                    .w(px(75.))
                                    .text_size(px(12.))
                                    .pl_2(),
                            )
                            .when(!page.profile.is_empty(), |d| d.child(heat(page, [&n])))
                            .child(syntax(text))
                            .on_click(cx.listener(move |s, _, _, cx| {
                                s.selected = Some(n);
                                cx.notify();
                            }))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.scroll)
        .flex_1();
        let mut view = col().flex_1().child(tools).child(rows);
        if let Some(line) = self.selected {
            view = view.child(self.details(page, line, cx));
        }
        view
    }

    fn details(&self, page: &Page, n: u32, cx: &mut Cx) -> Div {
        let snap = &page.snapshot;
        let mut head = bar().gap_3().child(muted(format!("Line {n}")));
        if let Some(metrics) = page.profile.get(&n) {
            for (name, value) in metrics.iter().take(4) {
                head = head.child(
                    div()
                        .text_color(rgb(HOT))
                        .child(format!("{name} {value:.1}")),
                );
            }
        }
        let close = button("close-line", "×", false, cx, |s, _| s.selected = None);
        let mut info = col()
            .flex_shrink_0()
            .border_t_1()
            .border_color(rgb(EDGE))
            .bg(rgb(PANEL));
        let op = snap
            .ops_on_line(n)
            .ok()
            .and_then(|mut ops| ops.next()?.ok())
            .and_then(|id| snap.op(id).ok());
        if let Some(op) = op {
            head = head
                .child(div().text_color(rgb(MINT)).child(op.opid))
                .child(muted(format!(
                    "{} operands   ·   {} results",
                    op.operands.len(),
                    op.results.len()
                )));
            info = info.child(head.child(spacer()).child(close));
            let mut links = vec![];
            for &v in op.operands.iter().take(16) {
                if let Ok(value) = snap.value(v) {
                    let pos = match value.def {
                        ValueDef::Result { op, .. } => snap.op(op).ok().and_then(|o| o.pos),
                        ValueDef::Arg { block, .. } => snap.block(block).ok().and_then(|b| b.pos),
                        _ => None,
                    };
                    if let Some(p) = pos {
                        links.push(("Definition", p.line));
                    }
                }
            }
            for &v in op.results.iter().take(16) {
                if let Ok(uses) = snap.uses(v) {
                    for u in uses.take(32).flatten() {
                        if let Ok(op) = snap.op(u.user)
                            && let Some(p) = op.pos
                        {
                            links.push(("Use", p.line));
                        }
                    }
                }
            }
            if !links.is_empty() {
                info = info.child(
                    row()
                        .id("refs")
                        .overflow_x_scroll()
                        .px_2()
                        .gap_1()
                        .h(px(34.))
                        .children(links.into_iter().enumerate().map(|(i, (label, line))| {
                            button(
                                ("ref", i),
                                format!("{label}   L{line}"),
                                true,
                                cx,
                                move |s, _| s.reveal(line),
                            )
                        })),
                );
            }
            if !op.attrs.is_empty() {
                info = info.child(
                    muted(
                        op.attrs
                            .into_iter()
                            .map(|a| format!("{}  {}", a.key, a.text))
                            .collect::<Vec<_>>()
                            .join("    ·    "),
                    )
                    .px_4()
                    .py_2()
                    .truncate(),
                );
            }
        } else {
            info = info.child(head.child(spacer()).child(close));
        }
        if let Some(links) = page.links.get(&n) {
            info = info.child(
                row()
                    .id("origins")
                    .overflow_x_scroll()
                    .px_2()
                    .gap_1()
                    .h(px(36.))
                    .child(muted("Attribution"))
                    .children(links.iter().enumerate().map(|(i, link)| {
                        let (step, line) = (link.step, link.line);
                        let arrow = if step < self.step { "←" } else { "→" };
                        button(
                            ("link", i),
                            format!(
                                "{arrow} {step} · L{line}.{} · {} {:.1}%",
                                link.column,
                                link.rule,
                                link.share * 100.
                            ),
                            true,
                            cx,
                            move |s, cx| {
                                s.step = step;
                                s.function = 0;
                                s.selected = Some(line);
                                s.change(View::Text, cx);
                            },
                        )
                    })),
            );
        }
        if let Ok(text) = snap.line(n)
            && text.len() > 96
        {
            info = info.child(
                div()
                    .id(("detail-text", n as usize))
                    .overflow_x_scroll()
                    .px_3()
                    .py_2()
                    .font_family(MONO)
                    .whitespace_nowrap()
                    .child(syntax(text.trim_end().into())),
            );
        }
        info
    }

    fn tree_view(&self, cx: &mut Cx) -> Div {
        let rows = uniform_list(
            "tree",
            self.tree.len(),
            cx.processor(|s, range: std::ops::Range<usize>, _, cx| {
                let page = s.page.as_ref().unwrap();
                let snap = &page.snapshot;
                range
                    .map(|i| {
                        let entry = &s.tree[i];
                        if entry.more.is_some() {
                            return row()
                                .w_full()
                                .h(px(30.))
                                .pl(px(12. + entry.depth as f32 * 18.))
                                .child(button(
                                    ("more", i),
                                    "Load more children…",
                                    true,
                                    cx,
                                    move |s, _| s.toggle(i),
                                ));
                        }
                        let (name, loc) = match snap.node(entry.id).map(|node| node.kind) {
                            Ok(NodeKind::Operation {
                                name,
                                symbol,
                                location,
                                ..
                            }) => (
                                format!(
                                    "{name} {}",
                                    symbol.map(|sym| format!("@{sym}")).unwrap_or_default()
                                ),
                                location,
                            ),
                            Ok(NodeKind::Block { label, location }) => (
                                format!("^{}", label.as_deref().unwrap_or("block")),
                                location,
                            ),
                            Ok(NodeKind::BlockArgument { index, ty, .. }) => {
                                (format!("argument {index}    {ty}"), None)
                            }
                            Ok(NodeKind::Result { index, ty, .. }) => {
                                (format!("result {index}    {ty}"), None)
                            }
                            Ok(NodeKind::Region) => ("region".into(), None),
                            Ok(kind) => (format!("{kind:?}"), None),
                            Err(e) => (e.to_string(), None),
                        };
                        let has = snap
                            .children(entry.id)
                            .is_ok_and(|mut r| r.next().is_some());
                        let mut line = row()
                            .w_full()
                            .h(px(30.))
                            .pl(px(12. + entry.depth as f32 * 18.))
                            .pr_3()
                            .gap_2();
                        let prefix = if !has {
                            " "
                        } else if entry.open {
                            "▾"
                        } else {
                            "▸"
                        };
                        line = line
                            .child(
                                button(
                                    ("tree", i),
                                    format!("{prefix}   {name}"),
                                    false,
                                    cx,
                                    move |s, _| s.toggle(i),
                                )
                                .flex_shrink(1.)
                                .min_w_0()
                                .justify_start()
                                .truncate()
                                .font_family(MONO),
                            )
                            .child(spacer());
                        if let Some((n, _)) = loc {
                            if !page.profile.is_empty() {
                                line = line.child(heat(page, [&n]));
                            }
                            line = line.child(button(
                                ("goto", i),
                                format!("L{n}  ↗"),
                                true,
                                cx,
                                move |s, _| s.reveal(n),
                            ));
                        }
                        line
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .track_scroll(&self.scroll);
        col()
            .flex_1()
            .child(bar().child(muted(
                "Expand nodes to inspect children. Select a line number to open its IR.",
            )))
            .child(rows)
    }

    fn diff_view(&self, diff: &analysis::Diff, cx: &mut Cx) -> Div {
        let build = self.build.as_ref().unwrap();
        let mut tools = bar()
            .child(div().truncate().child(format!(
                "{}    →    {}",
                build.steps[self.step - 1].label,
                build.steps[self.step].label
            )))
            .child(spacer());
        if diff.hunks.is_empty() {
            tools = tools.child(muted("No changes"));
        } else {
            tools = tools.child(muted(format!(
                "Change {} / {}",
                self.hunk + 1,
                diff.hunks.len()
            )));
            for (id, back) in [("↑", true), ("↓", false)] {
                tools = tools.child(button(id, id, false, cx, move |s, _| {
                    if let Some(Page {
                        content: Content::Diff(diff),
                        ..
                    }) = &s.page
                    {
                        s.hunk = cycle(s.hunk, diff.hunks.len(), back);
                        s.scroll
                            .scroll_to_item(diff.hunks[s.hunk], ScrollStrategy::Center);
                    }
                }));
            }
        }
        let rows = uniform_list(
            "diff",
            diff.rows.len(),
            cx.processor(|s, range: std::ops::Range<usize>, _, cx| {
                let page = s.page.as_ref().unwrap();
                let Content::Diff(diff) = &page.content else {
                    return vec![];
                };
                range
                    .map(|i| {
                        let r = &diff.rows[i];
                        let cell = |snap: &Snapshot, n: Option<u32>, color, side: usize| {
                            let mut d = row().flex_1().min_w_0().h_full().overflow_hidden();
                            if let Some(n) = n {
                                d = d
                                    .when(r.changed, |d| d.bg(rgb(color)))
                                    .child(
                                        muted(format!("{n:>5}")).pl_1().w(px(55.)).flex_shrink_0(),
                                    )
                                    .child(div().truncate().child(diff_text(
                                        snap,
                                        n,
                                        diff.inner.get(&i).map(|pair| pair[side]),
                                        side,
                                    )));
                            }
                            d
                        };
                        row()
                            .id(i)
                            .w_full()
                            .h(px(22.))
                            .font_family(MONO)
                            .text_size(px(12.))
                            .cursor_pointer()
                            .hover(|d| d.bg(rgb(EDGE)))
                            .child(
                                cell(&diff.old, r.left, 0x45272f, 0)
                                    .border_r_1()
                                    .border_color(rgb(EDGE)),
                            )
                            .child(cell(&page.snapshot, r.right, 0x173b34, 1))
                            .on_click(cx.listener(move |s, _, _, cx| {
                                if let Some(Page {
                                    content: Content::Diff(d),
                                    ..
                                }) = &s.page
                                    && let Some(n) = d.rows[i].right
                                {
                                    s.reveal(n);
                                    cx.notify();
                                }
                            }))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll)
        .flex_1();
        col().flex_1().child(tools).child(rows)
    }

    pub fn function_bar(&self, cx: &mut Cx) -> Div {
        let entries = &self.page.as_ref().unwrap().functions;
        let title = entries
            .get(self.function)
            .map(|f| f.name.clone())
            .unwrap_or_default();
        let mut top = bar()
            .child(button(
                "func",
                format!("{} / {}   ▾", self.function + 1, entries.len()),
                true,
                cx,
                |s, _| s.functions_open = !s.functions_open,
            ))
            .child(div().flex_1().truncate().px_2().child(title));
        if self.view == View::Program {
            for (id, name) in [
                ("code", "Code"),
                ("loops", "Loops"),
                ("dataflow", "Dataflow"),
                ("changes", "Changes"),
            ] {
                top = top.child(button(id, name, self.mode == id, cx, move |s, cx| {
                    s.mode = id;
                    s.reload(false, cx);
                }));
            }
        }
        let mut header = col().flex_shrink_0().child(top);
        if self.functions_open {
            header = header.child(
                uniform_list(
                    "functions",
                    entries.len(),
                    cx.processor(|s, range: std::ops::Range<usize>, _, cx| {
                        let page = s.page.as_ref().unwrap();
                        range
                            .map(|i| {
                                let entry = &page.functions[i];
                                button(
                                    i,
                                    format!("{}    ·    {} blocks", entry.name, entry.blocks),
                                    i == s.function,
                                    cx,
                                    move |s, cx| {
                                        s.function = i;
                                        s.functions_open = false;
                                        s.reload(false, cx);
                                    },
                                )
                                .justify_start()
                                .truncate()
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .h(px((entries.len().min(8) * 27) as f32)),
            );
        }
        header
    }

    fn program_view(&self, len: usize, note: Option<&str>, cx: &mut Cx) -> Div {
        let mut root = col().flex_1().child(self.function_bar(cx));
        if let Some(note) = note {
            root = root.child(muted(note.to_owned()).p_3());
        }
        root.child(
            uniform_list(
                "program",
                len,
                cx.processor(|s, range: std::ops::Range<usize>, _, cx| {
                    let page = s.page.as_ref().unwrap();
                    let Content::Program { lines, .. } = &page.content else {
                        return vec![];
                    };
                    range
                        .map(|i| {
                            let (text, ir) = &lines[i];
                            let n = ir.first().copied();
                            row()
                                .id(i)
                                .min_w(px(2600.))
                                .h(px(23.))
                                .line_height(px(23.))
                                .font_family(MONO)
                                .whitespace_nowrap()
                                .when(n.is_some(), |d| {
                                    d.cursor_pointer().hover(|d| d.bg(rgb(EDGE)))
                                })
                                .child(
                                    muted(n.map(|n| format!("{n:>6}")).unwrap_or_default())
                                        .w(px(70.))
                                        .pl_2(),
                                )
                                .when(!page.profile.is_empty(), |d| d.child(heat(page, ir)))
                                .child(syntax(text.clone()))
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    if let Some(n) = n {
                                        s.reveal(n);
                                        cx.notify();
                                    }
                                }))
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
            .track_scroll(&self.scroll)
            .flex_1(),
        )
    }
}

fn heat<'a>(page: &Page, lines: impl IntoIterator<Item = &'a u32>) -> Div {
    let cycles: f64 = lines
        .into_iter()
        .filter_map(|n| page.profile.get(n)?.get(&page.metric))
        .sum();
    div()
        .w(px(104.))
        .text_color(rgb(HOT))
        .text_size(px(11.))
        .when(cycles > 0., |d| d.child(format!("{cycles:.0}")))
}

fn line(snap: &Snapshot, n: u32) -> String {
    snap.line(n)
        .unwrap_or_else(|e| e.to_string())
        .trim_end_matches(['\r', '\n'])
        .replace('\t', "    ")
}

/// Color only the visible text. The lexical hints also work without dialects.
fn syntax(text: String) -> StyledText {
    let mut highlights = vec![];
    let mut start = None;
    for (i, ch) in text.char_indices().chain([(text.len(), ' ')]) {
        if ch.is_alphanumeric() || "_@%!.^".contains(ch) {
            start.get_or_insert(i);
            continue;
        }
        let Some(a) = start.take() else {
            continue;
        };
        let token = &text[a..i];
        let color = match token.as_bytes()[0] {
            b'@' | b'^' => MINT,
            b'0'..=b'9' => HOT,
            b'%' | b'!' => 0xbca3f5,
            _ if token.contains('.')
                || matches!(
                    token,
                    "fn" | "if" | "else" | "loop" | "return" | "while" | "let"
                ) =>
            {
                0x87bdfa
            }
            _ => continue,
        };
        highlights.push((
            a..i,
            HighlightStyle {
                color: Some(rgb(color).into()),
                ..Default::default()
            },
        ));
    }
    StyledText::new(text).with_highlights(highlights)
}

/// Convert the history engine's UTF-16 columns to GPUI byte indices.
fn diff_text(s: &Snapshot, n: u32, inner: Option<[u32; 2]>, side: usize) -> StyledText {
    let raw = s.line(n).unwrap_or_else(|e| e.to_string());
    let text = raw.trim_end_matches(['\r', '\n']);
    let Some([start, end]) = inner else {
        return StyledText::new(text.to_owned());
    };
    let offset = |col| {
        let mut units = 1;
        for (i, ch) in text.char_indices() {
            if units >= col {
                return i;
            }
            units += ch.len_utf16() as u32;
        }
        text.len()
    };
    let range = offset(start)..offset(end);
    let style = HighlightStyle {
        background_color: Some(rgb([0x963d50, 0x1f7659][side]).into()),
        ..Default::default()
    };
    StyledText::new(text.to_owned()).with_highlights((!range.is_empty()).then_some((range, style)))
}
