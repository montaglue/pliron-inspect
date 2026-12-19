# Native inspector

The experimental desktop client uses GPUI and GPUI Kit. It reads
[pliron-db](pliron-db.md) artifacts in place and loads recordings from the
selected library. It shares analysis code with the web server and runs
independently of the web UI.

## Build and run

The workspace selects Rust nightly through `rust-toolchain.toml`. If your
installed nightly predates Rust 1.100, run `rustup update nightly` before
building. The native crate requires Rust 1.100 or newer.

On Linux, use a graphical session with Vulkan, X11 or Wayland, fontconfig,
FreeType, libxcb, libxkbcommon and libxkbcommon-x11. The build needs their
development files, pkg-config, a C++ toolchain and CMake. Desktop file
pickers need a working desktop portal. A path on the command line also works.

On Ubuntu, install the native development packages if they are missing.

```sh
sudo apt install build-essential cmake pkg-config libfontconfig-dev libfreetype-dev \
  libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libvulkan1
```

From the repository root, build the desktop package and start it.

```sh
cargo build --release -p pliron-inspect-native
./target/release/pliron-inspect-native
```

Pass a project or a compilation file to open it directly.

```sh
./target/release/pliron-inspect-native /path/to/project
./target/release/pliron-inspect-native /path/to/project/target/release/pliron/program.pldb
```

Running the binary separately lets the dialect project use its own Rust
toolchain. Use a release build for performance measurements. The default
workspace members keep headless builds independent of the desktop libraries.
Test all crates with `cargo test --workspace`.

With no path the app offers a file or folder picker. For a Cargo project the
inspector uses offline Cargo metadata to locate the workspace target
directory, then scans profile and cross-target `pliron/` directories.
It also accepts legacy `.crabbit-traces` folders and individual `.crt`,
`.plir`, `.ptx` and `.pldb` files.

The experimental Crabbit backend on `experiment/pliron-db-artifacts`
writes indexed `.pldb` files. The desktop app reads those files directly
without loading dialects. It shows host passes first, then GPU passes
and PTX. Diffs stay within one pipeline. Rebuilding replaces the artifact.
The app checks for a replacement every second while viewing the file.
Recordings from the previous build stay separate.

- Text and IR Diff work without a dialect engine. For unindexed source, use
  **Dialects** or `--dialects DIR` to let [pliron-lsp](https://github.com/montaglue/pliron-lsp)
  build and run the project's engine. See the [installation instructions](../README.md#building-from-source).
  Alternatively, `--engine PATH` runs a compiled dialect engine directly.
  Choose a trusted project or executable. Opening a trace alone never selects
  an executable from its contents.
- **Index pass** adds a temporary semantic index to an open text input.
  Opening a semantic view builds it on demand. Reopening the source rebuilds
  the index when needed. Compiler `.pldb` files open read-only and use their
  embedded indexes.
- Use `--step N` for a zero-based pass and `--view` with `text`, `diff`,
  `program`, `cfg`, `tree`, `flamegraph`, `timeline`, `analysis` or `versions`.
  Timeline selects the measured snapshot of the active run.
  Launching with `--view analysis` selects the mapped step for an Nsight
  Compute recording and otherwise defaults to the last host pass.
- Use `--library DIR` to select the recording directory. The default on Linux
  is `$XDG_DATA_HOME/pliron-inspect/native`, usually under `~/.local/share`.
  Opening the app or a compilation works without creating the directory.

## Navigate

| Control | Action |
| --- | --- |
| Ctrl+O / Ctrl+Shift+O | Open a file or a folder |
| Ctrl+B / the P button | Toggle the pass list |
| Alt+Left / Alt+Right | Move one pass back or forward |
| Ctrl+F in Text | Find matching lines, or enter `:801` to jump to line 801 |
| Enter / Shift+Enter | Next or previous matching line |
| Click a line in Text | See metrics and the first operation, with links to definitions and uses when indexed |
| Arrows in IR Diff | Jump between changes against the preceding pass |
| Function selector | Choose a function for High-level and CFG |
| Tree disclosure / line number | Expand one level or jump to its text |
| Click a CFG block or high-level statement | Reveal the associated source line |
| Click a flame frame | Zoom into its children or open a leaf's source |
| Timeline arrows and −/+ | Pan and zoom the measured time window |
| Analysis event name | Select a metric and refresh the rankings |
| Analysis pass or line number | Inspect that pass or jump to the corresponding IR |

The rightmost numbers in the pipeline are line counts. Muted pass names
indicate unchanged IR. Orange dots mark passes with profile data. The gutter
reports the selected metric. Use **Attach recording** for perf, eBPF or
Heaptrack, or attach a [Nsight Compute report](profiling.md#nsight-compute).
Run and metric buttons cycle through available selections. A `.bpgo.crt` can contain both per-pass costs and
an execution timeline. The latter uses a representative sample at the center
of each display column, so zoom in to see brief intervals.

## Analysis

Open **Analysis** and step through the pipeline to compare the selected
pass with its predecessor. Start with the largest function and opcode
count changes. Click **IR Diff** to see edits that leave counts unchanged.
Line links for removed entries open the preceding pass.

With an attached recording, check event coverage before reading the
hotspot rankings. In the cycle attribution table, the pass button opens
the output and the line button opens the largest contributor in the input.
CPU function, branch and memory links refer to the final IR. The desktop shows
up to eight ranked entries per section and three related runs per position
or function. Use the [JSON report](profiling.md#analysis-report) for more
rows, exact columns, full stacks and all diagnostics.

For GPU work, open a `.ptx` file or the matching pliron compilation. Click
**Attach recording**, choose a `.ncu-rep` and select the matching line-info
cubin or host executable. A compilation artifact supplies its embedded
line map for cubin imports. For older inputs an optional line map picker
appears after the cubin picker. Cancel it to skip LLVM attribution.
**Analysis** shows launch duration, grid and block dimensions, available
throughput and occupancy counters, warp sampling reasons and SASS hotspots.
Click a reason to rank instructions by that metric. A line button opens the
linked PTX or IR position. An empty link indicates insufficient mapping data.

## Storage and current limits

The compiler's `.pldb` contains the IR. Attaching a recording creates a
directory under `<library>/external-<sha256>/` for that artifact. To inspect
a build on another machine, copy the artifact and its matching recording
directory, preserving the `external-<sha256>/run-*` paths. For example,
if the copied folder contains `program.pldb` and `library/external-…`, run

```sh
./target/release/pliron-inspect-native /path/to/program.pldb \
  --library /path/to/library --view analysis
```

The app opens `.crt`, `.plir` and `.ptx` inputs in temporary storage that
is released when the build closes. Keep the original files. Reopening the
same input finds its recordings under `<library>/build-<sha256>/runs/`.
The app ignores the old shared `ir.pldb` and its saved build manifests.
Existing files are left untouched.

An import retains the parsed profile header and one IR dump at a time.
Text fetches visible rows and searches by scanning lines on a worker. Tree
reads at most 256 child IDs per expansion. IR Diff reads two texts. The
dialect engine still parses a full selected snapshot. High-level, CFG,
Flamegraph and legacy Timeline temporarily reconstruct its complete model for the
shared Rust analyses. High-level Changes also needs the preceding model.
Legacy Timeline reads its sample arrays before indexing intervals by lane.
New recordings use SQLite time ranges and 192 bins per viewport. This path
can navigate back to Text without a semantic model.

The format is experimental. The app currently opens one view at a time.
Live language-server hover, verifier diagnostics, full reference lists, pass
blame and simultaneous panes remain future work.
