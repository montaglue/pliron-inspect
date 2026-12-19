use super::*;
use crate::ui::*;
use gpui_kit::prelude::*;
use pliron_inspect::render::flame;
use pliron_inspect_protocol::types::GraphDocument;
use std::collections::HashMap;

const COLORS: [u32; 8] = [
    0x6edfc2, 0x82acef, 0xf4b780, 0xc5a6ef, 0x85c8de, 0xf49291, 0xb1d990, 0xe6d594,
];

impl Inspector {
    pub fn graph_view(&self, graph: &Arc<GraphDocument>, cx: &mut Context<Self>) -> Div {
        let mut view = col().flex_1().child(self.function_bar(cx));
        let Some(layout) = graph.layout.as_ref() else {
            return view.child(message(
                "Graph layout unavailable for this function. Use Tree to inspect its blocks.",
            ));
        };
        view = view.child(
            bar()
                .child(muted(format!(
                    "{} nodes   ·   {} edges",
                    layout.nodes.len(),
                    layout.edges.len()
                )))
                .child(div().flex_1())
                .child(button("out", "−", false, cx, |s, _| {
                    s.graph_zoom(s.zoom / 1.25)
                }))
                .child(button(
                    "reset",
                    format!("{:.0}%", self.zoom * 100.),
                    true,
                    cx,
                    |s, _| s.graph_zoom(1.),
                ))
                .child(button("in", "+", false, cx, |s, _| {
                    s.graph_zoom(s.zoom * 1.25)
                })),
        );
        let z = self.zoom;
        let edges = graph.clone();
        let lines = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let mut path = PathBuilder::stroke(px(1.5));
                for edge in &edges.layout.as_ref().unwrap().edges {
                    for (i, p) in edge.points.iter().enumerate() {
                        let pt = bounds.origin + point(px(p.x * z), px(p.y * z));
                        if i == 0 {
                            path.move_to(pt);
                        } else {
                            path.line_to(pt);
                        }
                    }
                    if let [.., a, b] = edge.points.as_slice() {
                        let angle = (b.y - a.y).atan2(b.x - a.x);
                        let tip = bounds.origin + point(px(b.x * z), px(b.y * z));
                        for dir in [-0.48, 0.48] {
                            path.move_to(tip);
                            path.line_to(
                                tip - point(
                                    px((angle + dir).cos() * 7.),
                                    px((angle + dir).sin() * 7.),
                                ),
                            );
                        }
                    }
                }
                if let Ok(p) = path.build() {
                    window.paint_path(p, rgb(0x79a9ba));
                }
            },
        )
        .absolute()
        .size_full();
        let mut surface = div()
            .relative()
            .w(px(layout.width * z))
            .h(px(layout.height * z))
            .flex_shrink_0()
            .child(lines);
        let nodes: HashMap<_, _> = graph.nodes.iter().map(|n| (&n.id, n)).collect();
        for (i, pos) in layout.nodes.iter().enumerate() {
            let Some(node) = nodes.get(&pos.node_id) else {
                continue;
            };
            let lines = node
                .attrs
                .get("opLines")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|n| n.as_u64().map(|v| v as u32));
            let cycles: f64 = lines
                .clone()
                .filter_map(|n| {
                    self.page
                        .as_ref()?
                        .profile
                        .get(&n)?
                        .get(&self.page.as_ref()?.metric)
                })
                .sum();
            let line = lines.clone().next();
            let label = if cycles > 0. {
                format!(
                    "{}    ·    {cycles:.0} {}",
                    node.label,
                    self.page.as_ref().unwrap().metric
                )
            } else {
                node.label.clone()
            };
            let mut block = col()
                .id(("block", i))
                .absolute()
                .left(px(pos.x * z))
                .top(px(pos.y * z))
                .w(px(pos.width * z))
                .h(px(pos.height * z))
                .rounded_md()
                .bg(rgb(PANEL))
                .overflow_hidden()
                .border_1()
                .border_color(rgb(0x446279))
                .hover(|d| d.border_color(rgb(MINT)))
                .when(line.is_some(), |d| d.cursor_pointer())
                .on_click(cx.listener(move |s, _, _, cx| {
                    if let Some(line) = line {
                        s.reveal(line);
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .flex_shrink_0()
                        .bg(rgb(EDGE))
                        .text_color(rgb(MINT))
                        .px(px(9. * z))
                        .text_size(px((14. * z).max(6.)))
                        .line_height(px(30. * z))
                        .truncate()
                        .child(label),
                );
            if z > 0.35
                && let Some(text) = node.attrs.get("operationText").and_then(|v| v.as_array())
            {
                for op in text.iter().take((pos.height / 16.) as usize) {
                    block = block.child(
                        div()
                            .font_family("DejaVu Sans Mono")
                            .px(px(8. * z))
                            .text_size(px(12. * z))
                            .line_height(px(16. * z))
                            .flex_shrink_0()
                            .truncate()
                            .child(op.as_str().unwrap_or_default().to_owned()),
                    );
                }
            }
            surface = surface.child(block);
        }
        view.child(
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .id("cfg")
                .overflow_scroll()
                .track_scroll(&self.graph_scroll)
                .child(surface),
        )
    }

    fn graph_zoom(&mut self, zoom: f32) {
        let zoom = zoom.clamp(0.1, 2.);
        let bounds = self.graph_scroll.bounds().size;
        let center = point(bounds.width / 2., bounds.height / 2.);
        let offset = self.graph_scroll.offset();
        self.graph_scroll
            .set_offset(center - (center - offset) * (zoom / self.zoom));
        self.zoom = zoom;
    }

    pub fn flame_view(&self, graph: &flame::FlameGraph, cx: &mut Context<Self>) -> Div {
        if graph.total <= 0. {
            return message("No weight for this metric in this pass.");
        }
        let mut root = &graph.root;
        for &index in &self.flame_path {
            root = &root.children[index];
        }
        let mut top = bar()
            .child(button("back", "‹  Up", false, cx, |s, _| {
                s.flame_path.pop();
            }))
            .child(button("root", "Reset", false, cx, |s, _| {
                s.flame_path.clear()
            }))
            .child(div().flex_1().truncate().child(root.name.clone()))
            .child(muted(format!(
                "{:.0} {}    ·    {:.2}%",
                root.cycles,
                self.page.as_ref().unwrap().metric,
                root.cycles * 100. / graph.total
            )));
        if let Some(line) = root.line {
            top = top.child(button("go", "Open IR  ↗", true, cx, move |s, _| {
                s.reveal(line)
            }));
        }
        let mut surface = div().relative().w_full();
        let mut pending = vec![(root, 0usize, 0f32, self.flame_path.clone())];
        let mut depth = 0;
        let mut index = 0usize;
        while let Some((node, d, x, path)) = pending.pop() {
            let width = (node.cycles / root.cycles) as f32;
            if width < 0.001 {
                continue;
            }
            depth = depth.max(d);
            let mut left = x;
            for (i, child) in node.children.iter().enumerate() {
                let mut next = path.clone();
                next.push(i);
                pending.push((child, d + 1, left, next));
                left += (child.cycles / root.cycles) as f32;
            }
            let line = node.line;
            let leaf = node.children.is_empty();
            let color = COLORS[(d + node.name.len()) % COLORS.len()];
            let label = format!("  {}    {:.1}%", node.name, width * 100.);
            surface = surface.child(
                div()
                    .id(("frame", index))
                    .absolute()
                    .left(relative(x))
                    .w(relative(width))
                    .h(px(31.))
                    .top(px(d as f32 * 32.))
                    .border_r_1()
                    .border_color(rgb(BG))
                    .bg(rgb(color))
                    .text_color(rgb(BG))
                    .cursor_pointer()
                    .hover(|d| d.bg(rgb(FG)))
                    .line_height(px(31.))
                    .truncate()
                    .when(width > 0.025, |d| d.child(label))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if leaf && let Some(n) = line {
                            s.reveal(n);
                        } else {
                            s.flame_path = path.clone();
                        }
                        cx.notify();
                    })),
            );
            index += 1;
        }
        col()
            .flex_1()
            .child(top)
            .child(muted("Click a frame to zoom. Click an operation to open its IR.").p_3())
            .child(
                div()
                    .id("flame")
                    .overflow_y_scroll()
                    .flex_1()
                    .px_3()
                    .child(surface.h(px((depth + 1) as f32 * 32.))),
            )
    }

    pub fn timeline_view(&self, chart: &analysis::TimeChart, cx: &mut Context<Self>) -> Div {
        let t = &chart.data;
        let duration = t.duration as f64 / 1e6;
        let width = 1. / self.zoom;
        let start = self.start;
        let mut top = bar()
            .child(muted(format!(
                "{} samples   ·   {:.3} ms",
                t.samples, duration
            )))
            .child(div().flex_1());
        for (id, delta) in [("‹", -0.5), ("›", 0.5)] {
            top = top.child(button(id, id, false, cx, move |s, _| {
                s.start = (s.start + delta * width).clamp(0., 1. - width)
            }));
        }
        top = top
            .child(button("less", "−", false, cx, |s, _| s.time_zoom(0.5)))
            .child(button(
                "reset-time",
                format!("{:.0}×", self.zoom),
                true,
                cx,
                |s, _| {
                    s.zoom = 1.;
                    s.start = 0.;
                },
            ))
            .child(button("more", "+", false, cx, |s, _| s.time_zoom(2.)));
        let mut body = col()
            .gap_1()
            .p_4()
            .id("times")
            .overflow_y_scroll()
            .flex_1()
            .child(row().justify_between().pb_2().children((0..=4).map(|i| {
                muted(format!(
                    "{:.3} ms",
                    (start + width * i as f32 / 4.) as f64 * duration
                ))
            })));
        let mut id = 0usize;
        for lane in 0..t.lanes as usize {
            let mut strip = div().relative().h(px(42.)).flex_shrink_0().bg(rgb(PANEL));
            for (place, x, w) in chart.intervals(lane, start, width) {
                let event = &t.places[place];
                let n = event.line;
                let color = if n.is_none() {
                    EDGE
                } else {
                    COLORS[place % COLORS.len()]
                };
                strip = strip.child(
                    div()
                        .id(("time", id))
                        .absolute()
                        .h_full()
                        .left(relative(x))
                        .w(relative(w))
                        .bg(rgb(color))
                        .border_r_1()
                        .border_color(rgb(BG))
                        .text_color(rgb(BG))
                        .truncate()
                        .line_height(px(42.))
                        .when(w > 0.035, |d| d.child(format!("  {}", event.name)))
                        .when(n.is_some(), |d| d.cursor_pointer().hover(|d| d.bg(rgb(FG))))
                        .on_click(cx.listener(move |s, _, _, cx| {
                            if let Some(n) = n {
                                s.reveal(n);
                                cx.notify();
                            }
                        })),
                );
                id += 1;
            }
            body = body.child(strip);
        }
        body=body.child(muted("Each row shows a deeper scope. Zoom in for short intervals or select a colored span to open the IR.").pt_3());
        col().flex_1().child(top).child(body)
    }

    fn time_zoom(&mut self, factor: f32) {
        let center = self.start + 0.5 / self.zoom;
        self.zoom = (self.zoom * factor).clamp(1., 65536.);
        self.start = (center - 0.5 / self.zoom).clamp(0., 1. - 1. / self.zoom);
    }
}

impl Inspector {
    pub fn activity_view(
        &self,
        chart: &pliron_profile::query::Activity,
        metric: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let (lo, hi) = chart.full;
        let (start, end) = (chart.start, chart.end);
        let width = end - start;
        let total: f64 = chart.bins.iter().map(|b| b.total).sum();
        let count: u64 = chart.bins.iter().map(|b| b.count).sum();
        let max = chart.bins.iter().map(|b| b.total).fold(0., f64::max);
        let mut top = bar()
            .child(muted(format!("{count} events    ·    {total:.1} {metric}")))
            .child(div().flex_1());
        let zoom = (width / 2).max(1);
        let center = start + (width - zoom) / 2;
        for (id, label, next, len) in [
            (
                "pan-left",
                "‹",
                start.saturating_sub(width / 2).max(lo),
                width,
            ),
            ("zoom", "Zoom in", center, zoom),
            ("pan-right", "›", (start + width / 2).min(hi - width), width),
            ("overview", "Reset", lo, hi - lo),
        ] {
            top = top.child(button(id, label, false, cx, move |s, cx| {
                s.load_window(false, Some((next, next + len)), cx);
            }));
        }
        let bars = row()
            .items_end()
            .h(px(214.))
            .gap(px(1.))
            .bg(rgb(PANEL))
            .children(chart.bins.iter().enumerate().map(|(i, b)| {
                let line = b.line;
                let height = if b.total > 0. {
                    (b.total / max * 210.).max(2.)
                } else {
                    0.
                };
                div()
                    .id(("bucket", i))
                    .flex_1()
                    .h(px(height as f32))
                    .bg(rgb(match line {
                        None => EDGE,
                        Some(n) => chart
                            .leaders
                            .iter()
                            .position(|&(l, _)| l == n)
                            .map_or(DIM, |i| COLORS[i]),
                    }))
                    .when_some(line, |d, n| {
                        d.cursor_pointer()
                            .hover(|d| d.bg(rgb(FG)))
                            .on_click(cx.listener(move |s, _, _, cx| {
                                s.reveal(n);
                                cx.notify();
                            }))
                    })
            }));
        let axis = row().justify_between().children((0..=4).map(|i| {
            muted(format!(
                "{:.3} ms",
                ((start - lo) as f64 + width as f64 * i as f64 / 4.) / 1e6
            ))
        }));
        let mut body=col().id("recorded-activity").overflow_y_scroll().p_4().gap_2()
            .child(muted(format!("Largest bin    {max:.1} {metric}")))
            .child(bars.flex_shrink_0())
            .child(axis)
            .child(muted("Events grouped by start time. The color marks the largest mapped contribution in each bin.").pt_2());
        if !chart.leaders.is_empty() {
            body = body.child(
                row()
                    .pt_2()
                    .child("Hot lines in this window")
                    .child(div().flex_1())
                    .child(muted(metric.to_owned())),
            );
        }
        for (i, &(line, value)) in chart.leaders.iter().enumerate() {
            let source = self
                .page
                .as_ref()
                .and_then(|p| p.snapshot.line(line).ok())
                .unwrap_or_default();
            let share = if total > 0. { value / total * 100. } else { 0. };
            body = body.child(
                row()
                    .id(("hot-line", i))
                    .gap_3()
                    .h(px(26.))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .px_2()
                    .hover(|d| d.bg(rgb(PANEL)))
                    .child(div().size(px(9.)).rounded_sm().bg(rgb(COLORS[i])))
                    .child(muted(format!("L{line}")).w(px(62.)))
                    .child(div().flex_1().truncate().child(source.trim().to_owned()))
                    .child(muted(format!("{share:.2}%")))
                    .child(div().w(px(118.)).text_right().child(format!("{value:.0}")))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        s.reveal(line);
                        cx.notify();
                    })),
            );
        }
        col().child(top).child(body)
    }
}
