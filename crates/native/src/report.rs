//! Inspection of immutable snapshots and independent recording evidence.
mod gpu;
use super::*;
use crate::ui::*;
use gpui_kit::prelude::*;
use pliron_profile::report::{Change, Evidence, Report, Runtime};
use std::collections::BTreeMap;

type Cx<'a> = Context<'a, Inspector>;
const AMBER: u32 = 0xffb778;

fn compact(value: f64) -> String {
    for (scale, suffix) in [(1e12, "T"), (1e9, "G"), (1e6, "M"), (1e3, "k")] {
        if value.abs() >= scale {
            return format!("{:.2}{suffix}", value / scale);
        }
    }
    if value.fract() == 0. {
        format!("{value:.0}")
    } else {
        format!("{value:.2}")
    }
}

fn metrics(map: &BTreeMap<String, f64>) -> String {
    map.iter()
        .map(|(k, &v)| format!("{} {k}", compact(v)))
        .collect::<Vec<_>>()
        .join("    ·    ")
}

fn heading(title: impl Into<SharedString>, note: impl Into<SharedString>) -> Div {
    row()
        .flex_shrink_0()
        .pt_3()
        .pb_2()
        .gap_3()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(15.))
                .child(title.into()),
        )
        .child(muted(note).truncate())
}

fn item() -> Div {
    row()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .py_1()
        .gap_3()
        .border_t_1()
        .border_color(rgb(EDGE))
}

fn link(id: &'static str, i: usize, step: usize, line: Option<u32>, cx: &Cx) -> impl IntoElement {
    if let Some(line) = line.filter(|line| *line > 0) {
        button((id, i), format!("L{line}"), true, cx, move |s, cx| {
            s.step = step;
            s.function = 0;
            s.selected = Some(line);
            s.change(View::Text, cx);
        })
        .w(px(67.))
        .into_any_element()
    } else {
        muted("—").w(px(67.)).into_any_element()
    }
}

fn meter(value: f64, total: f64) -> Div {
    let share = if total > 0. {
        (value / total).clamp(0., 1.)
    } else {
        0.
    };
    let label = if share > 0. && share < 0.0005 {
        "<0.1%".into()
    } else if (0.9995..1.).contains(&share) {
        ">99.9%".into()
    } else {
        format!("{:.1}%", share * 100.)
    };
    row()
        .flex_shrink_0()
        .gap_2()
        .child(
            div().bg(rgb(EDGE)).rounded_sm().h(px(6.)).w(px(74.)).child(
                div()
                    .bg(rgb(MINT))
                    .rounded_sm()
                    .h_full()
                    .w(relative(share as f32)),
            ),
        )
        .child(div().w(px(55.)).text_right().child(label))
}

fn summary(r: &Report, cx: &Cx) -> Div {
    let old = r.structure.before.as_ref();
    let new = &r.structure.after;
    let mut header = row().gap_3().flex_shrink_0().child(
        div()
            .text_size(px(18.))
            .font_weight(FontWeight::SEMIBOLD)
            .truncate()
            .child(format!("{}   {}", r.step, r.label)),
    );
    if let Some(previous) = &r.previous {
        header = header
            .child(muted(format!("from {previous}")).truncate())
            .child(div().flex_1())
            .child(button("compare", "IR Diff  →", true, cx, |s, cx| {
                s.change(View::Diff, cx)
            }));
    }
    let mut counts = row().gap_2();
    for (label, v, before) in [
        ("Body operations", new.operations, old.map(|v| v.operations)),
        ("Blocks", new.blocks, old.map(|v| v.blocks)),
        ("Functions", new.functions, old.map(|v| v.functions)),
        ("Text bytes", new.bytes, old.map(|v| v.bytes)),
    ] {
        let mut stat = row()
            .gap_2()
            .child(div().text_size(px(19.)).child(v.to_string()));
        if let Some(n) = before {
            let change = i128::from(v) - i128::from(n);
            stat = stat.child(muted(if change == 0 {
                "±0".to_owned()
            } else {
                format!("{change:+}")
            }));
        }
        counts = counts.child(
            col()
                .flex_1()
                .rounded_md()
                .bg(rgb(PANEL))
                .px_3()
                .py_2()
                .child(muted(label))
                .child(stat),
        );
    }
    col()
        .flex_shrink_0()
        .gap_2()
        .child(header)
        .child(counts)
        .when(!new.indexed || old.is_some_and(|b| !b.indexed), |d| {
            d.child(muted(
                "Estimated body counts from printed IR where no semantic index exists.",
            ))
        })
}

fn changes(id: &'static str, label: &'static str, rows: &[Change], step: usize, cx: &Cx) -> Div {
    let mut section = col().flex_1().child(heading(
        label,
        if step == 0 {
            "operations"
        } else {
            "before → after"
        },
    ));
    if rows.is_empty() {
        return section.child(muted(if step == 0 {
            "No entries"
        } else {
            "No count changes"
        }));
    }
    for (i, c) in rows.iter().enumerate() {
        let n = if c.line.is_some() {
            step
        } else {
            step.saturating_sub(1)
        };
        let count = c
            .before
            .map_or_else(|| c.after.to_string(), |v| format!("{} → {}", v, c.after));
        section = section.child(
            item()
                .child(link(id, i, n, c.line.or(c.previous_line), cx))
                .child(div().flex_1().truncate().child(c.name.clone()))
                .child(muted(count)),
        );
    }
    section
}

fn hotspots(r: &Runtime, step: usize, cx: &Cx) -> Div {
    let mut body = col().flex_shrink_0();
    let Some(cost) = r.costs.iter().find(|c| c.step == step) else {
        return body.child(heading(
            "Attribution",
            format!("No {} attributed to this pass", r.metric),
        ));
    };
    let note = if let Some(total) = cost.total {
        format!(
            "{} {}   ·   {} positions",
            compact(total),
            r.metric,
            cost.positions
        )
    } else {
        format!("{} per operation   ·   shared block estimates", r.metric)
    };
    body = body.child(heading("Hottest IR positions", note));
    if cost.components.len() > 1 {
        body = body.child(muted(metrics(&cost.components)).pb_2());
    }
    for (i, h) in r.hotspots.iter().enumerate() {
        let mut detail = col().flex_1().child(
            div()
                .truncate()
                .font_family("DejaVu Sans Mono")
                .child(h.source.clone()),
        );
        if h.components.len() > 1 || !h.components.contains_key(&r.metric) {
            detail = detail.child(muted(metrics(&h.components)).truncate());
        }
        for other in h.other_runs.iter().take(3) {
            detail = detail.child(
                muted(format!(
                    "Run {}  {:?}    {}",
                    other.run,
                    other.collector,
                    metrics(&other.metrics)
                ))
                .truncate(),
            );
        }
        body = body.child(
            item()
                .child(link("hotspot", i, step, Some(h.line), cx))
                .child(detail)
                .child(div().child(compact(h.value)))
                .when_some(cost.total, |d, total| d.child(meter(h.value, total))),
        );
    }
    body
}

fn recording(r: &Runtime, last: usize, cx: &Cx) -> Div {
    let e = &r.evidence;
    let mut body = col().flex_shrink_0().child(heading(
        format!("Run {}   ·   {:?}", r.run, r.collector),
        "Recorded events   /   coverage by observation",
    ));
    let stat = matches!(r.collector, pliron_profile::Collector::Stat);
    let mut events: Vec<_> = e.events.iter().collect();
    if events.len() > 8 {
        events.sort_by_key(|e| (e.metric != r.metric, std::cmp::Reverse(e.observations)));
        body = body.child(muted(format!(
            "Showing 8 of {} event kinds. Use the metric button to cycle through all events.",
            events.len()
        )));
        events.truncate(8);
    }
    for (i, event) in events.into_iter().enumerate() {
        let name = event.metric.clone();
        let mut entry = item()
            .child(button(
                ("event", i),
                name.clone(),
                name == r.metric,
                cx,
                move |s, cx| {
                    if let Some(build) = &mut s.build {
                        Arc::make_mut(build).metric = name.clone();
                        s.change(View::Analysis, cx);
                    }
                },
            ))
            .child(div().child(compact(event.total)))
            .child(div().flex_1());
        if e.gpu.is_some() {
            entry = entry.child(muted(format!(
                "{} single-site matches   ·   {} observations",
                event.mapped, event.observations
            )));
        } else if stat {
            entry = entry.child(muted("Whole workload"));
        } else {
            entry = entry
                .child(muted(format!(
                    "{} with stacks    ·    {} mapped    ·    {} unmapped",
                    event.with_stack,
                    event.mapped,
                    event.observations - event.mapped
                )))
                .child(meter(event.mapped as f64, event.observations as f64));
        }
        body = body.child(entry);
    }
    if let Some(d) = &e.durations {
        body = body.child(
            item()
                .child(div().child(r.metric.clone()))
                .child(muted(format!(
                    "Median  {} ns     ·     p95  {} ns     ·     p99  {} ns",
                    d.p50, d.p95, d.p99
                ))),
        );
    }
    if !r.decisions.is_empty() {
        body = body.child(heading(
            "Estimated cycle attribution",
            "by pass   /   jump to largest input contributor",
        ));
        for (i, d) in r.decisions.iter().take(8).enumerate() {
            let n = d.step;
            let mut entry = item()
                .child(button(
                    ("pass", i),
                    format!("{}  {}", n, d.label),
                    false,
                    cx,
                    move |s, cx| s.select(n, cx),
                ))
                .child(div().text_color(rgb(AMBER)).child(d.rule.clone()))
                .child(div().flex_1())
                .child(div().child(compact(d.cycles)));
            if let Some(total) = r.costs.iter().find(|c| c.step == n).and_then(|c| c.total) {
                entry = entry.child(meter(d.cycles, total));
            }
            body = body.child(entry.child(link("owner", i, n - 1, Some(d.owner_line), cx)));
        }
    }
    if let Some(heap) = &e.heap {
        body = body.child(heading(
            "Live heap",
            format!(
                "{} allocations    ·    {} B allocated    ·    {} B peak    ·    {} B at end",
                heap.allocations,
                compact(heap.allocated_bytes as f64),
                compact(heap.peak_bytes as f64),
                compact(heap.final_live_bytes as f64)
            ),
        ));
        for (i, s) in heap.sites.iter().enumerate() {
            body = body.child(
                item()
                    .child(link("heap", i, last, s.line, cx))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .child(s.symbol.clone().unwrap_or_else(|| "Unresolved".into())),
                    )
                    .child(muted(format!(
                        "{} B at global peak    ·    {} B at end",
                        compact(s.peak_live_bytes as f64),
                        compact(s.final_live_bytes as f64)
                    ))),
            );
        }
    }
    body
}

fn breakdown(e: &Evidence, metric: &str, last: usize, cx: &Cx) -> Div {
    let mut body = col().flex_shrink_0();
    if !e.functions.is_empty() {
        body = body.child(heading(
            "Mapped functions",
            format!("{metric}   /   jump to hottest mapped line"),
        ));
        for (i, f) in e.functions.iter().enumerate() {
            let mut details = col()
                .flex_1()
                .child(div().truncate().child(f.symbol.clone()));
            for other in f.other_runs.iter().take(3) {
                details = details.child(
                    muted(format!(
                        "Run {}  {:?}    {}",
                        other.run,
                        other.collector,
                        metrics(&other.metrics)
                    ))
                    .truncate(),
                );
            }
            body = body.child(
                item()
                    .child(link("function", i, last, f.hottest_line, cx))
                    .child(details)
                    .child(muted(format!("{} events", f.count)))
                    .child(div().child(compact(f.value))),
            );
        }
    }
    if !e.threads.is_empty() {
        body = body.child(heading("Threads", metric.to_owned()));
        for t in &e.threads {
            let pid = t
                .pid
                .map(|pid| format!("PID {pid}    "))
                .unwrap_or_default();
            body = body.child(
                item()
                    .child(div().flex_1().child(format!("{pid}TID {}", t.tid)))
                    .child(muted(format!(
                        "{} events    ·    max {}",
                        t.count,
                        compact(t.longest)
                    )))
                    .child(div().child(compact(t.value))),
            );
        }
    }
    if !e.stacks.is_empty() {
        body = body.child(heading("Recorded stacks", metric.to_owned()));
        for s in &e.stacks {
            body = body.child(
                item()
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .child(s.stack.trim().replace('\n', "  →  ")),
                    )
                    .child(muted(format!("{} events", s.count)))
                    .child(div().child(compact(s.value))),
            );
        }
    }
    if !e.branches.is_empty() {
        body = body.child(heading(
            "Recorded branch edges",
            "prediction flags   /   final IR lines",
        ));
        for (i, b) in e.branches.iter().enumerate() {
            body = body.child(
                item()
                    .child(link("from", i, last, b.source_line, cx))
                    .child(div().child(format!("{} → {}", b.source, b.target)))
                    .child(link("to", i, last, b.target_line, cx))
                    .child(div().flex_1())
                    .child(muted(format!(
                        "{} observed    ·    {} predicted    ·    {} missed",
                        b.observations, b.predicted, b.mispredicted
                    ))),
            );
        }
    }
    if !e.memory.is_empty() {
        body = body.child(heading(
            "Memory samples",
            "perf data source   /   final IR lines",
        ));
        for (i, m) in e.memory.iter().enumerate() {
            body = body.child(
                item()
                    .child(link("memory", i, last, m.line, cx))
                    .child(
                        div()
                            .flex_1()
                            .child(m.data_source.clone().unwrap_or_else(|| "Unknown".into())),
                    )
                    .child(muted(format!(
                        "{} samples    ·    {} distinct addresses",
                        m.samples, m.addresses
                    ))),
            );
        }
    }
    body
}

impl Inspector {
    pub fn report_view(&self, report: &Report, cx: &Cx) -> Div {
        let step = report.step;
        let gpu = report
            .runtime
            .as_ref()
            .and_then(|r| r.evidence.gpu.as_ref());
        let last = gpu
            .and_then(|g| g.step)
            .unwrap_or_else(|| self.build.as_ref().map_or(step, |b| b.steps.len() - 1));
        let ptx = self
            .build
            .as_ref()
            .is_some_and(|b| b.source.extension().is_some_and(|s| s == "ptx"));
        let mut body = col()
            .flex_1()
            .id("analysis")
            .overflow_y_scroll()
            .px_5()
            .py_4()
            .gap_2();
        if let Some(g) = gpu {
            body = body.child(gpu::view(g, last, cx));
        }
        if !ptx {
            body = body.child(summary(report, cx));
        } else if gpu.is_none() {
            body = body.child(heading(
                "PTX source",
                format!("{} lines", report.structure.after.lines),
            ));
        }
        if let Some(r) = &report.runtime {
            if gpu.is_some() {
                body = body
                    .child(hotspots(r, step, cx))
                    .child(recording(r, last, cx));
            } else {
                body = body
                    .child(recording(r, last, cx))
                    .child(hotspots(r, step, cx));
            }
        } else {
            body = body.child(
                muted("Select or attach a recording to see runtime costs and coverage.").pt_2(),
            );
        }
        if !ptx {
            body = body.child(
                row()
                    .flex_shrink_0()
                    .items_start()
                    .gap_5()
                    .child(changes(
                        "symbol",
                        "Functions",
                        &report.structure.functions,
                        step,
                        cx,
                    ))
                    .child(changes(
                        "opcode",
                        "Opcodes",
                        &report.structure.opcodes,
                        step,
                        cx,
                    )),
            );
        }
        if let Some(r) = &report.runtime {
            body = body.child(breakdown(&r.evidence, &r.metric, last, cx));
            if !r.diagnostics.is_empty() || !r.stops.is_empty() {
                body = body.child(heading(
                    "Coverage notes",
                    format!(
                        "{} diagnostics    ·    {} propagation stops",
                        r.diagnostics.len(),
                        r.stops.len()
                    ),
                ));
                for (key, n) in r.diagnostics.iter().take(8) {
                    body = body.child(
                        item()
                            .child(div().flex_1().child(key.clone()))
                            .child(muted(n.to_string())),
                    );
                }
                for (symbol, reason) in r.stops.iter().take(8) {
                    body = body.child(
                        item()
                            .child(div().flex_1().truncate().child(symbol.clone()))
                            .child(muted(reason.clone())),
                    );
                }
            }
        }
        col().flex_1().child(body)
    }
}
