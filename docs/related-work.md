# Compiler explorers and runtime profiles

**LingoDB-CT** is the closest match for the inspector's linked views.
**Umbra** shows how to attribute samples across several lowering steps. Both
suggest a useful first test for [the native inspector](design.md). Can a
user select a hot machine instruction, see which operations produced it,
and tell how much of its cost we can explain at each pass?

## Following an operation through the compiler

**[LingoDB-CT](https://db.in.tum.de/~jungmair/papers/lingodb-ct.pdf)**
links a SQL query plan, successive MLIR snapshots, perf-annotated assembly
and an execution timeline. Figure 4 shows how selecting a TopK operator
highlights its implementation at other levels. The
[profiling guide](https://www.lingo-db.com/docs/ForDevelopers/Debugging/)
describes how to produce a report for the [viewer](https://ct.lingo-db.com/).

The important detail is in Figure 3. When LingoDB prints a snapshot, it
preserves the previous locations in the text, then updates each live
operation's location to point into the file it just wrote. A rewrite that
copies a location now points back one step. The viewer uses these links
for [selection and IR diffs](https://github.com/lingo-db/webinterface/blob/e72bb8b97b6ba3401c98e801a25e13b5cec07ded/frontend/packages/insights/src/ProfilingView.js#L107-L196).
Its [graph builder](https://github.com/lingo-db/webinterface/blob/e72bb8b97b6ba3401c98e801a25e13b5cec07ded/frontend/packages/common/MLIRLayerAnalysis.js#L1-L15)
stores one parent ID per child and a list in the other direction.
For pliron, keep original source locations intact and allow multiple
parents. Fusion can combine operations from several places, as illustrated
by MLIR's [FusedLoc](https://mlir.llvm.org/docs/Dialects/Builtin/#fusedloc).

**[Umbra's Tailored Profiling](https://db.cit.tum.de/~beischl/papers/Profiling_Dataflow_Systems_on_Multiple_Abstraction_Levels.pdf)**
records links during each lowering step in a tagging dictionary. Later,
the profiler uses that dictionary to relate machine samples to operators
and pipelines. Section 4.2 also identifies a different source of ambiguity.
If two callers execute the same helper, the helper's address alone cannot
identify the caller. A captured stack can help. Without that evidence,
retain the sample at the helper.

## Interactions worth borrowing

| Tool | What a user can do | Application to pliron-inspect |
| --- | --- | --- |
| [V8 Turbolizer](https://chromium.googlesource.com/v8/v8/+/refs/heads/main/tools/turbolizer/) | Follow a [node's history](https://github.com/v8/v8/blob/main/tools/turbolizer/src/views/history-view.ts) through compiler phases and optionally show perf counts alongside disassembly. | Jump from a sampled instruction to the pass where the selected code changed. Keep the instruction and observed counts visible while stepping back. |
| [OpenXLA XProf](https://openxla.org/xprof/graph_viewer) | Jump from a profile to an operation in optimized HLO, expand a fusion and explore nearby nodes. Runtime metrics overlay the static graph. | Load the neighborhood of the selected operation first. Let users expand it without constructing the entire CFG. |
| [GraalVM profdiff](https://github.com/oracle/graal/blob/master/compiler/docs/Profdiff.md) | Inspect inlining and optimization trees for one compilation experiment, optionally prioritizing hot compilations with a profile. | Offer a list of passes that affected a hot function. A changed optimization alone does not prove what caused the cost. |
| [Microsoft Profile Explorer](https://microsoft.github.io/profile-explorer/site/timeline-panel.html) | Highlight functions active in a selected thread and interval, or filter the whole profile to that selection. | Make highlighting and recomputing totals separate actions. Only synchronize recordings from the same execution with compatible clocks. |

## Keeping large recordings usable

[HPCToolkit](https://hpctoolkit.gitlab.io/hpctoolkit/2025.1.2/users/quickstart.html)
separates capture, binary structure recovery, database construction and
viewing. Crabbit can supply pass history and emitted code ranges directly.
The inspector still has to verify the linked executable, resolve module
mappings and associate measurements with that particular compilation.

[Eclipse Trace Compass](https://archive.eclipse.org/tracecompass/doc/stable/org.eclipse.tracecompass.doc.dev/Generic-State-System.html)
keeps intervals on disk and reuses them when a trace reopens. Its guide
compares storing all intervals with replaying events from checkpoints.
Full indexes can exceed the recording's size. A useful benchmark here is
to reopen a run and pan a narrow time window, measuring memory, disk space
and latency for both thread states and live heap.

Collector semantics determine what a time filter can answer.

- **perf** can give an instruction address and timestamp for each sample.
  Preserve the event and period. A cycle sample and an instruction sample
  have different meanings.
- **eBPF** tools such as [BCC offcputime](https://github.com/iovisor/bcc/blob/master/tools/offcputime_example.txt)
  can sum off-CPU time by stack in the kernel. Those totals cannot recover
  individual waits. Keep switch and wakeup timestamps for the timeline,
  with separate intervals for time blocked and time runnable.
- **[Heaptrack](https://apps.kde.org/heaptrack/)** records allocations with
  stacks. To explain a heap peak, find allocations still live at that
  instant, including those allocated before the visible window. Summing
  each call site's independent peak can overstate the actual peak.

### Local perf import check

One 50.53 MB ARM64 tiled GEMM recording was read with three tools.
The counts below measure records in the file. Estimating hardware event
totals would also require the sampling periods.

| Reader | Cycle samples | Instruction samples | Throttle records | Unthrottle records |
| --- | ---: | ---: | ---: | ---: |
| `perf report --stdio --stats` 6.17.13 | 328,604 | 908,599 | 9,072 | 9,072 |
| [Perfetto Trace Processor](https://perfetto.dev/docs/design-docs/trace-processor-architecture) 60.0 | 328,604 | 908,599 | 9,072 skipped | 9,072 skipped |
| [linux-perf-data](https://docs.rs/linux-perf-data/0.13.0/linux_perf_data/) 0.13.0 | 328,604 | 908,599 | 9,072 parsed | 9,072 parsed |

For Perfetto, group `perf_sample` by `perf_session_id`, look up the event
names in `perf_counter_track` and check `stats` for `perf_record_skipped`
with indices 5 and 6. The processor also reported a clock synchronization
warning. This test checks record counts only. It cannot establish whether
timestamps align with another recording.

The Rust scan used `PerfFileReader::parse_file` and parsed each kernel
record, counting by event attribute and record type. All 1,237,203 samples
had addresses and timestamps. None had a call chain. The underlying
[sample parser in linux-perf-event-reader 0.10.2](https://github.com/mstange/linux-perf-event-reader/blob/21d9b0c76e508d6b05a2ba508c3f0c87d904a279/src/sample.rs#L150-L197)
reads branch entries, weight and data source without exposing them on
`SampleRecord`. That limitation comes from inspecting the code. A richer
recording is needed to test those fields end to end.

The [inspector importer](../crates/profile/src/perf.rs) now decodes the
raw sample payload to retain those fields. A local check on the same GEMM
recording matched 328,366 cycle and 908,267 instruction samples to IR.
For all 48 steps shared with the old Crabbit profile, the nonzero rounded
operation metrics in common matched. The cycle timeline line assignments
also matched. Inspect reached one further step by checking the instruction
bodies across `apply-module-linkage`. It stopped at `lower-dialect-mir`,
which lacks an operation mapping in this trace. The test covers one AArch64
program.

Keep the original recording and report missing or skipped fields. Before
choosing a reader, check branch stacks, memory samples, lost records and
call chains against perf on recordings that actually contain them.

## A first test for backward attribution

Crabbit's previous BPGO implementation runs backward passes on pairs of
live pliron functions. Its exported profile identifies operations by line
and column. The [native legacy importer](../crates/profile/src/library.rs)
sums those values by line for display. A line can contain several
operations, so keep that aggregation at the display layer. In the new
design, operation links belong to the compilation and cost estimates
belong to an analysis of a particular measurement.

1. With no recordings, navigate in both directions between adjacent steps
   using the compilation ID, step ordinal and snapshot-local operation ID.
   Distinguish compiler-provided origins, inferred matches and missing links.
2. Attach a recording to a verified executable and resolve one hot instruction
   through its function-relative byte range to the final operations. Keep
   the raw observation available even if an earlier pass has no match.
3. Follow a fused instruction with 100 cycle samples back to two inputs.
   Highlight both. Show the 100 samples once as shared until a pass-specific
   rule can justify a split. Show estimated shares and any remainder.
   Check that the total still accounts for exactly 100 samples at each step.
4. Follow an eBPF wait and a Heaptrack allocation through their stacks.
   Reuse the operation links. Keep durations, allocation counts and live
   bytes separate, and leave ambiguous observations at their known scope.

This makes operation history useful before a run exists. It also allows
the inspector to change an attribution rule and replay a recording without
recompiling or rewriting the immutable IR.
