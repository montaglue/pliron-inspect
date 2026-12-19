# Native inspector design

The goal is to inspect a compilation larger than the available working memory.
Opening a pass, finding a symbol or scrolling through a timeline should cost
roughly as much as the data requested. Changing the UI toolkit alone still
leaves the cost of reading every snapshot and building complete models.

The [related work survey](related-work.md) compares existing compiler viewers
and profilers and reports a local test of two perf importers.

## Decisions

**Keep IR storage reusable.** [pliron-db](pliron-db.md) lives in this workspace
as an independent Rust library. It understands pliron snapshots. The inspector
owns the interpretation of a snapshot as the result of a particular pass,
how it relates to other builds and how runtime evidence maps back to it.

**Preserve the original text.** The immutable source can be archived before
dialects are available. A structural index gives operations, values, blocks
and regions snapshot-local identities. Parser spans connect these nodes and
syntax occurrences to the source. Attach additional analysis properties and
named links separately, so later analyses can share the same IR. An operation's
printed text can be retrieved even if its dialect implementation is absent.

**Keep only the latest successful compilation of each build output.**
Crabbit exports an immutable record containing the full pass history of
that compilation. The inspector discovers it with zero runs. Text, IR Diff,
High-level, CFG and Tree work immediately from the indexed snapshots.
Measurements can arrive later, from another process or machine.

**Keep analysis in pliron-inspect.** Crabbit's role ends with publishing
compilation facts such as pass order, source positions, provenance and
machine code ranges. The inspector interprets recordings, matches operations,
propagates costs, compares passes and reports where those inferences stop.
Each import stores its results separately from the immutable compilation.
The CLI and desktop query the same analysis library. Reanalyzing a recording
requires neither recompilation nor a mutable pliron context.

**Defer compiler feedback.** The inspector does not rewrite IR, recommend
pass settings to the compiler or feed profiles into a subsequent build.
Attribution explains a measured run. Testing whether a different compiler
decision improves performance requires a separate experiment.

| Entity | Relationships to keep |
| --- | --- |
| Compilation | Project, compiler configuration, target, emitted artifacts and ordered pass steps |
| Pass step | Compilation, ordinal, label, IR snapshot and any provenance supplied by the compiler |
| Execution | Exact binary or device artifact, arguments, workload and machine |
| Measurement | Execution, collector, event, unit, sample period and raw recording |
| Attribution | Input measurement, analysis version, compilation, pass ordinal, snapshot and operation or location |
| Derived view | Input identities and analysis version, so stale results can be discarded |

**Keep the query boundary independent of the UI.** Views should request
ranges, summaries and graph neighborhoods. A common selection should carry
the compilation, pass ordinal, snapshot, optional operation or source
location and optional execution or measurement. An operation number only
has meaning within its snapshot. Cross-pass navigation needs explicit
provenance or a documented matching algorithm.

## Publication and replacement

The experimental Crabbit rustc backend publishes a compilation artifact
under Cargo's target directory. For example, consecutive release builds of the same binary
reuse `target/release/pliron/my_program.pldb`. Cargo's target triple and
profile directories separate cross builds. Libraries and tests use the
linked output filename including Cargo's disambiguating suffix.

The path stays stable across builds. Each successful compilation gets a
fresh ID in its metadata. Crabbit writes a temporary artifact, closes it
and atomically replaces the published file on success. Failed builds leave
the last complete artifact in place. No build history or automatic archive
is kept.

When a workspace opens, the inspector resolves its target directory,
scans for published artifacts and opens a selected file directly. While
viewing the compilation, the app checks the file modification time once per
second. On replacement it reopens the file, discards stale view results
and loads the new compilation's runs. Recordings retain
their original compilation and executable identities. Reusing a path
never transfers measurements to the new build.

## CPU performance collectors

The [first collector implementation](profiling.md) supports **perf**, **eBPF** and **Heaptrack**.
The table describes the target coverage of the inspector.
Each can supply data independently. The inspector keeps the original
recording and indexes its events separately from the immutable compilation.

| Source | What to capture | What the inspector can show |
| --- | --- | --- |
| [perf](https://man7.org/linux/man-pages/man1/perf-record.1.html) | Sampled events, instruction addresses, call chains, branch stacks and memory events where available, plus [counter totals and intervals](https://man7.org/linux/man-pages/man1/perf-stat.1.html) | Hot operations, call paths, observed CFG edges and run statistics |
| [eBPF](https://bpftrace.org/docs/release_024/language) | Scheduler switches and wakeups, syscall entry and exit, I/O and synchronization events, with user stacks when available | When a thread was blocked or waiting to run, and which call path led to the wait |
| [Heaptrack](https://apps.kde.org/heaptrack/) | Allocation and free events, sizes and allocation stacks | Allocation counts, cumulative bytes, live heap over time, peak usage and temporary allocations by call site |

For perf, preserve the event definitions, sampling periods, execution
context, module mappings and build IDs. Keep hardware-specific fields
when present. Show lost records, throttling, counter running time and
unresolved samples so a user can judge coverage. Choose event groups
based on the recording machine's capabilities.

For eBPF, define a versioned event format for the inspector's probes.
Include the clock, process and thread identities, event type, payload
and optional stack reference. Report dropped events and incomplete waits.
For Heaptrack, resolve the allocation stack to the nearest identifiable
call site in the compiled program and retain the rest of the stack.
Keep events without a reliable operation match at their known scope.

For example, perf may show a hot loop, eBPF may show its thread waiting
on a lock, and Heaptrack may identify repeated allocations inside the
loop. Overlay events on one timeline only for the same execution with
compatible clocks. Compare separate executions of the same build by
function or operation and label each run explicitly.

## GPU performance with Nsight Compute

The [GPU collector](profiling.md#nsight-compute) separates launch counters
from instruction observations. Each launch has a recording-local ordinal,
kernel name, launch geometry, device, context and stream. The original
counter values and units remain scoped to that launch. Source observations
retain their SASS addresses, kernel-relative offsets and sampling reasons.
Nsight Compute can replay kernels to collect measurements. Launch durations
alone cannot reconstruct a wall-clock timeline.

For Crabbit, the inspector verifies the PTX embedded in the report against
the supplied cubin and checks instruction offsets and opcodes. The PTX
line map connects those positions to LLVM operation IDs scoped by kernel.
One line can have several parents or a synthetic origin. Store the shares
separately from raw measurements so the total sampled weight is recoverable.
Without source correlation, launch counters and SASS remain useful on
their own. CPU backward rules never run on GPU instructions.

## From a compilation to a profile

1. **Export.** While the dialects are loaded, Crabbit records the ordered
   pass steps, original IR text, structural indexes and source spans. It
   includes the provenance available across passes and the final mapping
   from function-relative machine-code byte ranges to operations. An IR
   text span and an encoded instruction range are different coordinates.
2. **Discover.** The inspector reads the compilation ID from the published
   artifact. Two steps can reuse one snapshot and still have
   distinct ordinals and provenance. An identical IR digest alone cannot
   identify the binary that ran.
3. **Attach a run.** Associate one or more recordings with the execution.
   The inspector retains the recording, workload, machine and exact
   executable identity. If linking happens after Crabbit's export, record
   the association between the emitted object and the linked binary
   separately. Keep recordings with ambiguous matches available for later
   resolution. A matching filename alone is insufficient.
4. **Attribute.** Resolve sampled addresses using the executing module's
   load address and symbol layout, then look up the final operations in
   the compiler's byte-range map. Walk adjacent snapshots backward one
   function at a time. Preserve unmatched samples and report where
   provenance runs out. Keep sampled costs distinct from estimates
   propagated to earlier passes. Run-wide counters stay at run scope.
5. **Inspect.** Selecting a run adds its metrics to the existing pass views
   and makes its available flamegraph and timeline data accessible. A second
   run adds another selection under the same compilation. A missing metric
   is distinct from a measured zero.

The first end-to-end check should discover one compilation and inspect it
without the compiler installed. Attach perf and eBPF recordings from one
run and a Heaptrack recording from a second. Verify that both runs share
the IR and only the first two recordings share a timeline.
Rebuild the same output and verify that only the new compilation appears,
with all its pass steps and no measurements from the previous build.

## Native workspace target

Preserve all eight web views and make linked navigation possible across
simultaneously open panes. The existing browser remains available while the
native experiment develops.

| View | Data needed for interaction |
| --- | --- |
| Text | Visible lines, profile gutter, diagnostics, hover, definitions and references |
| IR Diff | Aligned ranges, paired operations, intraline changes, folding and pass blame |
| High-level | Structured code, loops, dataflow and pass changes for a selected function |
| CFG | Blocks, successors, nested regions, loop clusters and profile annotations |
| Tree | Children of expanded nodes, sizes and profile shares |
| Flamegraph | Aggregated costs over the selected function, loop, block and operation hierarchy |
| Timeline | Samples or aggregates for a time window at the current zoom level |
| Versions | Current build outputs and their associated executions |

Keep the IR-specific alignment and blame logic in Rust. A general-purpose
diff widget would need to honor the same pairings as the history analysis.
For large views, move parsing, indexing and layout off the UI thread and
discard stale results when the selection changes.

## First desktop implementation

[pliron-profile](profiling.md) shares the native archive reader and keeps
each recording in a separate directory. Its SQLite database contains events,
stacks, capture diagnostics, per-operation costs and the attribution links
used in that analysis. The [Analysis report](profiling.md#analysis-report)
compares adjacent passes without a recording. With a recording it shows
measurement coverage, estimated costs by pass and evidence from other
runs of the same compilation and executable. It uses a single cached
recording summary while the user moves between passes.
The first port covers Crabbit's LLVM and AArch64 backward rules. Compiler
publication, full provenance without a run and combining recordings on a
shared clock remain open.

The prototype still imports legacy `.crt` and `.bpgo.crt` files. The latter
can supply previously computed profiles for comparison. The target workflow
has no dependency on the `crabbit-bpgo` executable or an annotated trace.

The [native client](native.md) uses GPUI and GPUI Kit. Text and IR Diff use
virtual lists with a shared row per aligned pair in the diff. This lets the
inspector control the database reads and apply the same Rust history
analysis as the server. Zed's editor is a separate dependency and is outside
the first implementation.

The inspector reads each compiler database directly and uses its SHA-256
digest to find recordings. Text imports share identical snapshots within
the open trace and release their temporary storage when the build closes.
A worker serializes expensive operations and a generation number keeps old
results from replacing the current selection. The shared high-level and graph
analyses still materialize a selected model. The web client keeps its
existing loading path.

## Open choices

- **Inspector catalog.** SQLite with WAL is a candidate for the relationships
  above. Compare libSQL or Turso if replication or concurrent writers become
  important. Benchmark large event queries before adding a columnar store.
  The IR page backend is a separate choice.
- **Deployment.** Local operation and a laptop inspecting a remote build host
  should use the same conceptual queries. The process boundary, transport,
  authentication and offline behavior remain open.
- **Materialization.** Reading a persistent model is the first milestone.
  Loading a selected region into a live pliron context will require resolving
  dialects, symbols, external uses and shared types. Running arbitrary compiler
  passes out of core is a separate research question.
