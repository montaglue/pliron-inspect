use super::*;
use pliron_profile::nsight::Gpu;

pub(super) fn view(g: &Gpu, step: usize, cx: &Cx) -> Div {
    let mut pane = col().flex_shrink_0().child(heading(
        "Nsight Compute",
        format!(
            "{} kernel {}   /   longest duration first",
            g.launch_count,
            if g.launch_count == 1 {
                "launch"
            } else {
                "launches"
            }
        ),
    ));
    for (i, l) in g.launches.iter().enumerate() {
        let mut counters = vec![];
        let mut device = format!("Device {}", l.device);
        for c in &l.counters {
            let name = match c.name.as_str() {
                "device__attribute_display_name" => {
                    device = c.value.clone();
                    continue;
                }
                "sm__warps_active.avg.pct_of_peak_sustained_active" => "Occupancy",
                "sm__throughput.avg.pct_of_peak_sustained_elapsed" => "SM",
                "gpu__compute_memory_throughput.avg.pct_of_peak_sustained_elapsed" => "Memory",
                "dram__throughput.avg.pct_of_peak_sustained_elapsed" => "DRAM",
                "l1tex__t_sector_hit_rate.pct" => "L1 hits",
                "lts__t_sector_hit_rate.pct" => "L2 hits",
                "launch__registers_per_thread" => "Registers/thread",
                _ => continue,
            };
            counters.push(format!(
                "{name} {}{}",
                c.value,
                if c.unit == "%" { "%" } else { "" }
            ));
        }
        let duration = l
            .duration_ns
            .map_or_else(|| "".into(), |ns| format!("{:.3} µs", ns / 1e3));
        pane = pane.child(
            item().child(link("kernel", i, step, l.line, cx)).child(
                col()
                    .flex_1()
                    .gap_1()
                    .child(
                        row()
                            .gap_2()
                            .child(muted(format!("#{}", l.launch)))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(l.kernel.clone()),
                            )
                            .child(div().flex_1())
                            .child(muted(format!("{} fields", l.counter_count)))
                            .child(div().text_color(rgb(MINT)).child(duration)),
                    )
                    .child(
                        muted(format!(
                            "{}    ·    Stream {}    ·    Grid {}    ·    Block {}",
                            device, l.stream, l.grid, l.block
                        ))
                        .truncate(),
                    )
                    .when(!counters.is_empty(), |d| {
                        d.child(div().child(counters.join("    ·    ")))
                    }),
            ),
        );
    }
    if !g.stalls.is_empty() {
        let mut stalls = g.stalls.iter().collect::<Vec<_>>();
        stalls.sort_by(|a, b| b.1.total_cmp(a.1));
        let total = stalls.iter().map(|(_, n)| **n).sum();
        pane = pane.child(heading(
            "Warp samples by reason",
            "select a reason to rank instructions",
        ));
        for (i, (metric, &v)) in stalls.into_iter().take(5).enumerate() {
            let key = metric.clone();
            pane = pane.child(
                item()
                    .child(button(
                        ("stall", i),
                        match metric.trim_start_matches("gpu.stall.") {
                            "long_sb" => "Long scoreboard".to_string(),
                            "short_sb" => "Short scoreboard".to_string(),
                            "no_inst" => "No instruction".to_string(),
                            other => other.replace('_', " "),
                        },
                        metric == &g.metric,
                        cx,
                        move |s, cx| {
                            if let Some(build) = &mut s.build {
                                Arc::make_mut(build).metric = key.clone();
                                s.change(View::Analysis, cx);
                            }
                        },
                    ))
                    .child(div().flex_1())
                    .child(div().child(compact(v)))
                    .child(meter(v, total)),
            );
        }
    }
    if !g.instructions.is_empty() {
        pane = pane.child(heading(
            "SASS instructions",
            format!(
                "{}    ·    {} of {} linked to PTX",
                g.metric,
                compact(g.with_ptx),
                compact(g.weight)
            ),
        ));
        for (i, p) in g.instructions.iter().enumerate() {
            let ptx = p.ptx_line.map_or_else(String::new, |n| format!("PTX {n}"));
            pane = pane.child(
                item()
                    .child(link("pc", i, step, p.line, cx))
                    .child(muted(format!("#{}   +0x{:x}", p.launch, p.offset)).w(px(105.)))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .font_family("DejaVu Sans Mono")
                            .child(p.sass.clone()),
                    )
                    .child(muted(ptx))
                    .child(div().child(compact(p.value)))
                    .child(meter(p.value, g.weight)),
            );
        }
    }
    if !g.origins.is_empty() {
        pane = pane.child(heading(
            "Crabbit PTX line map",
            format!(
                "{}    ·    {} of {} with an origin",
                g.metric,
                compact(g.with_origin),
                compact(g.weight)
            ),
        ));
        for (i, o) in g.origins.iter().enumerate() {
            let name = if o.op.starts_with("ptx:") {
                o.op.clone()
            } else {
                format!("LLVM op {}", o.op)
            };
            pane = pane.child(
                item()
                    .child(link("gpu-origin", i, step, o.line, cx))
                    .child(div().child(name))
                    .child(muted(o.kernel.clone()).truncate())
                    .child(div().flex_1())
                    .child(div().child(compact(o.value)))
                    .child(meter(o.value, g.weight)),
            );
        }
    }
    pane
}
