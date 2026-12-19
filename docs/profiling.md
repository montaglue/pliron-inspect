# Linux recordings and backward attribution

`pliron-profile` runs without GPUI, a dialect engine or Crabbit's old profile
tool. It can capture on a workload host and import on a separate analysis
machine. The [native app](native.md) reads the same library. The
[related work survey](related-work.md) covers the designs we compared.

## Try an existing recording

Use a compilation artifact or trace, the exact ELF executable and the
recording. Replace the paths below with the files for one build.

```sh
cargo build --release -p pliron-profile
cargo build -p pliron-inspect-native
profile=target/release/pliron-profile
trace=path/to/target/release/pliron/program.pldb
bin=path/to/program

"$profile" import "$trace" path/to/perf.data --collector perf --binary "$bin"
"$profile" list "$trace"
target/debug/pliron-inspect-native "$trace" --view timeline
```

Alternatively, open the compilation in the desktop app, click **Attach
recording**, select a recording and then its executable. The picker recognizes
`.data`, `.stat`, `.ebpf`, `.heaptrack`, `.gz`, `.zst`, `.ncu-rep` and
Nsight raw-page `.csv`. For an explicit CPU
machine code map, use the CLI with `--map` before opening the app. Both
commands accept `--library DIR`. Listing and analyzing a compilation read
its IR directly. Attaching a run creates the recording directory on demand.

The newest run opens first. Click the run button to cycle through recordings
and the original compilation. Click the metric to change the gutter, CFG and
flamegraph weights. In Timeline, select a bar or hot line to inspect its IR.
Select a profiled line in Text to follow the attribution links to earlier or
later passes. Links show the rule and the estimated cost share for that step.

## Analysis report

The desktop **Analysis** tab and `pliron-profile analyze` use the same
queries. The CLI prints JSON. Both default to the GPU mapping step for
Nsight Compute and the final host pass otherwise.
Pass numbers start at zero and run numbers start at one. Omit `--run` to
use the selected recording, or pass `--run 0` for the compilation alone.

```sh
"$profile" analyze "$trace" --run 0 --step 1
"$profile" analyze "$trace" --limit 20 > report.json
"$profile" analyze "$trace" --run 1 --metric cycles --step 1
target/debug/pliron-inspect-native "$trace" --view analysis
```

`structure` counts direct body operations and blocks in named `.func`
operations. It ranks functions and opcodes by absolute count change from
the preceding pass. At step zero it ranks by size. Indexed snapshots use
the immutable graph. Source-only snapshots use estimates from Crabbit's
printed syntax and indentation. The report reads one operation or source
line at a time and keeps counts by symbol and opcode. An unchanged count
can still hide a rewrite. Inspect the diff to check it.

`runtime` is present only for an attached recording. Its sections separate
the scope of each result.

| Section | Interpretation |
| --- | --- |
| `evidence.events` | Observations, total recorded weight, mapped observations and weight, and stack coverage per event kind. Unmapped observations stay in the denominator. Stat counters describe the whole workload. |
| `evidence.functions`, `threads`, `stacks` | Rankings for the selected raw event. Functions include mapped sites only. Stacks group identical recorded paths. |
| `evidence.branches`, `memory` | Sampled branch entries and prediction flags, plus raw perf data source values and distinct addresses by final IR line. Unknown prediction flags contribute only to observations. Older imports retain addresses and need reimporting for endpoint links. |
| `evidence.durations` | Nearest-rank median, p95 and p99 in nanoseconds for one eBPF interval kind. Scheduler and syscall intervals may overlap. |
| `evidence.heap` | Allocated bytes, live bytes at the global peak and live bytes at the end. Site contributions use one peak event in recording order, even when timestamps tie. |
| `evidence.gpu` | Kernel launches, selected counters, SASS instruction weights, warp sampling reasons, PTX coverage and Crabbit origins. |
| `costs`, `hotspots` | Attributed positions by pass and ranked line/column pairs at the selected pass. Execution estimates can repeat across a block, so they have no pass total. |
| `decisions` | Estimated cycles first assigned to a category by each backward rule, with the largest receiving position in the pass input. Unattributed cycles represent uncertainty. |
| `diagnostics`, `stops` | Import warnings and the last backward rule reached for affected functions. |

The `cycles` ranking includes direct cycles and the register allocation,
ABI, frame, mid-end and unattributed components. A decision's percentage
uses the attributed total at that step. The same costs appear across
multiple passes. Adding totals across steps would count them repeatedly.
These estimates cannot establish the speedup from changing a pass.

Related runs require matching compilation and binary digests. Hotspots
match exact pass, line and column. Functions match mapped symbols so a
function-only Heaptrack attribution stays at function scope. Each result
keeps its run number, collector, recording digest and units. No clocks or
values are merged. `--limit` sets the size of ranked lists from 1 to 100
and defaults to 10. Per-pass totals and diagnostics remain complete.

## Nsight Compute

Use `--collector nsight` for NVIDIA Nsight Compute. Capture and binary
report import use [NVIDIA's ncu CLI](https://docs.nvidia.com/nsight-compute/NsightComputeCli/index.html)
on `PATH`. PTX attribution also uses `nvdisasm`. The CLI exports the raw
and source pages to temporary files. Once imported, the desktop and
analysis commands read the local database without a GPU or CUDA tools.

### Capture a workload

Set `bin` to the executable that launches the kernel. Pass program arguments
after `--`. The default section set is `detailed`. Use `--ncu-set` to change
it and repeat `--ncu-arg` for individual ncu options. Nsight Compute can
replay kernels and can require GPU counter permissions.

```sh
profile=target/release/pliron-profile
bin=path/to/host-program
"$profile" capture --collector nsight --binary "$bin" -o workload.ncu-rep \
  --ncu-arg=--launch-count=1 -- --size small
```

### Import an existing report

For launch counters and SASS rankings, supply the host executable.
Matching kernel symbols can receive launch counts and durations.

```sh
"$profile" import kernel.crt workload.ncu-rep --collector nsight --binary "$bin"
"$profile" analyze kernel.crt
"$profile" counters kernel.crt --launch 1 --filter throughput
```

For PTX positions, select the exact `.cubin` that ran, assembled with
`ptxas --generate-line-info`. The PTX must be available in the report.
For Crabbit compilation artifacts the importer checks the stored PTX against
the cubin, then reads the embedded line map and device `llvm-op-ids` pass.
For legacy traces, add the matching `.ptx.linemap.json` emitted with
`CRABBIT_PTX_LINEMAP=1` or `CRABBIT_PROFILE_MAP=1`.

```sh
"$profile" import program.pldb workload.ncu-rep --collector nsight --binary kernel.cubin
```

A standalone PTX file also works as a target for source correlation.

```sh
"$profile" import kernel.ptx workload.ncu-rep --collector nsight \
  --binary kernel.cubin --map kernel.ptx.linemap.json
"$profile" analyze kernel.ptx --metric gpu.samples --limit 20
target/debug/pliron-inspect-native kernel.ptx --view analysis
```

Use the matching `.crt`, `.plir` or `.pldb` in place of `kernel.ptx` to
link to IR positions. For combined capture and import, `--binary` launches
the workload and `--cubin` identifies the GPU image used for attribution.

```sh
"$profile" record kernel.crt --collector nsight --binary "$bin" \
  --cubin kernel.cubin --map kernel.ptx.linemap.json -- --size small
```

For a portable counter export, run the first command on a machine with
Nsight Compute. The second needs only the raw CSV, compilation and host
ELF. The raw page has no instruction-level source table.

```sh
ncu --import workload.ncu-rep --page raw --csv --print-units base \
  --print-kernel-base mangled > workload.csv
"$profile" import kernel.crt workload.csv --collector nsight --binary "$bin"
```

### Read GPU results

- **Launches** are numbered from one in raw-page order. Analysis ranks
  them by duration and retains the original profiler IDs. `counters` emits
  JSON lines for all stored raw fields with their values and units. Use
  `--run`, `--launch` and `--filter` to narrow the output. Percentages and
  ratios stay per launch. Summed kernel durations can include overlap.
- **Instruction weights** include `gpu.samples`, `gpu.instructions`,
  `gpu.thread_instructions` and `gpu.stall.*` when collected. Warp sampling
  is statistical. A sample at an instruction does not establish which
  instruction caused a delay. Reasons describe those samples and must
  not be added to the sample count. Repeated identical SASS exports within
  a launch count once. Ambiguous source order leaves launch data intact.
- **Source mapping** checks embedded PTX text, kernel names, offsets and
  SASS opcodes. Use one matching PTX module per import. A line map has no
  binary digest, so its association with the build is user supplied.
  Multi-parent lines split weight evenly. Synthetic `ptx:*` labels stay
  visible. Only unique operation IDs on the `llvm-op-ids` step or a single
  numbered IR snapshot produce LLVM links. The raw mapped-event count
  includes single-site matches. Split contributions appear in position
  costs and `evidence.gpu.origins`. No CPU backward rules run on these data.

## CPU capture

Each command launches the workload once. Install the corresponding tool on
the recording host. Pass workload arguments after `--`.

```sh
"$profile" capture --collector perf --binary "$bin" -o run.data -- --size large
"$profile" capture --collector stat --binary "$bin" -o counters.stat
"$profile" capture --collector ebpf --binary "$bin" -o waits.ebpf
"$profile" capture --collector heaptrack --binary "$bin" -o memory.heaptrack
```

Transfer the recording and matching executable to the inspection machine.
Import each with the corresponding collector. To collect and attach in one
command, use `record` with the compilation path. If the compilation or
executable changes during capture, the command leaves the recording at
the reported path and refuses to attach it to the replacement.

```sh
"$profile" record "$trace" --binary "$bin" --collector perf \
  --events cycles:u,instructions:u,cache-misses:u --period 100003 -- --size large
```

- **perf** records user cycles and instructions by default, with frame-pointer
  call chains, CPU and period. Use `--events` to select events supported by
  the recording machine and repeat `--perf-arg` for perf options, for example
  `--perf-arg=-b` for branch stacks on supported hardware. Offline import
  accepts binary perf.data. It checks the executable build ID against mapped
  modules, tracks mappings by process and resolves addresses to function
  offsets. Event attributes, sample periods, call-chain addresses, raw
  payloads, branches, memory fields, throttle transitions and loss counts
  are available in the run database when present. Unknown periods produce
  sample counts. The importer does not unwind DWARF stacks.
- **stat** reads semicolon-delimited `perf stat --no-big-num -x ';'` output
  with optional interval timestamps. Counters stay at run scope. The
  original row includes units and counter running time. Unavailable counters
  appear in diagnostics.
- **eBPF** uses the [bpftrace probes](../crates/profile/src/scheduler.bt) for
  scheduler switches, wakeups and syscall entry/exit on the workload's
  threads. The recording host needs permission to run these probes. The
  importer accepts the inspector's v1 monotonic format and verifies the
  executable digest in its header. It orders events by timestamp before
  pairing them by process and thread. An observed wakeup separates blocked
  time from runnable time. A missing wakeup on a sleeping task leaves the
  interval classified as off-CPU. Syscall duration can overlap either
  interval. Never sum those categories as elapsed time. A stack with a
  resolvable caller offset can identify an operation. Missing or incomplete
  stacks can leave the event at thread scope.
- **Heaptrack** reads interpreted formats 1–3, plain, gzip or Zstandard.
  Allocation and free events use Heaptrack's millisecond time markers.
  Allocation count, cumulative allocated bytes, freed bytes, end-of-run
  live bytes and peak bytes have different meanings. The peak contribution
  of a function is its live allocation size at the first global peak.
  A matching stack symbol alone identifies a function. The importer never
  guesses an instruction offset from a function name. Check
  `allocations_without_stack` and `allocations_without_ir_frame` in the
  run diagnostics when allocations appear only in run totals.

## Binding a compilation to machine code

With the experimental Crabbit exporter, open
`target/<profile>/pliron/<binary>.pldb`. CPU collectors check the selected
executable against the image SHA-256 stored after linking. The inspector
loads encoded ranges by sampled symbol, resolves operation IDs in the final
host pass and follows provenance through earlier host passes. Device passes
and PTX have separate coordinates. The importer keeps measurements outside
the artifact and keys them by compilation file digest. A rebuild at the
same path gets a separate set of runs.

For existing Crabbit traces ending in `aarch64-encode`, the importer
reconstructs layout including fall-through branches and multiword
instructions. The executable-to-trace association is user supplied.
A perf build ID verifies the recording against the executable. Legacy
trace files, Heaptrack and stat recordings lack a comparable automatic
proof of the whole association.

For other instruction layouts or a generic snapshot archive, supply `--map map.json`.
The map names every snapshot in order. SHA-256 digests cover the exact
compilation file and executable. Use `sha256sum` to obtain them.
A minimal single-step map looks like this.

```json
{
  "compilation_sha256": "<digest of the .pldb or .crt file>",
  "binary_sha256": "<digest of the executable>",
  "steps": ["emit"],
  "ranges": [
    {"symbol":"work","start":0,"end":5,"line":17,"column":9,"instructions":1}
  ]
}
```

Ranges are half-open byte offsets relative to the function symbol.
Line and column are one-based positions in the final snapshot. Column is
optional when the line contains only one operation. `instructions` defaults
to one. A missing range stays unresolved. An explicit map takes precedence over
embedded ranges after both digest checks.

## What the backward walk computes

The inspector reads indexed operations from immutable pliron-db snapshots.
For older source-only dumps it reads the Crabbit printer's function, block,
operation and outlined attribute syntax. The fallback is specific to that
printer. It retains compact records for relevant functions in two adjacent
steps. It never constructs a mutable pliron context.

Cycle and instruction estimates use the recorded period. Block executions
are estimated from retired instructions divided by the block's static
instruction count. An ordinary expansion takes the largest execution
estimate, while unrolled instances add their executions. Other additive
costs split evenly among eligible origins. The port follows instruction
selection IDs, merged sources, inline sites, clones, replacements and
machine-operation alignment. Synthesized frame, ABI and allocator costs
have their own cycle metrics. Unknown changed passes stop each affected
function independently. The manifest records where and why.

New imports use analysis revision 2. For `apply-module-linkage`, the
inspector checks LLVM function block layout, operation order and printed
instruction lines before carrying costs through linkage metadata changes.
The `linkage` origin rule identifies these links. Existing runs retain their
original analysis and stay readable. Reimport their recordings to apply the
new rule and resolve perf branch endpoints.

The selected recording stays separate from the IR. Each import publishes
a directory with the original `recording`, optional `map.json`, `run.json`
and `profile.sqlite`. Reimporting creates a new analysis. The desktop
aggregates operations by line for display. SQLite retains columns, original
event values, attribution shares and both directions of each traversed link.

```sql
SELECT kind, count(*), total(value) FROM event GROUP BY kind;
SELECT kind, sum(count) FROM health GROUP BY kind;
SELECT line, col, metric, value FROM cost WHERE step = 10 ORDER BY value DESC LIMIT 20;
SELECT * FROM origin WHERE step = 10 AND line = 17;
```

One recording currently represents one run. The UI keeps timelines
independent and groups timestamped observations by start time in the
visible range. Derived estimates without timestamps have no separate
timeline. The comparison [design](design.md) also describes future
cross-collector clock alignment. Compiler feedback for a subsequent
rebuild remains outside this inspector port.
