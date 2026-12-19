# pliron-db

The original UTF-8 IR is the source of truth. A snapshot can start with just
the text. The structural index adds nodes, ordered edges and source spans.
Separate annotations add facts and relationships without changing the source
or its structural index. Reading a database requires no running dialect engine.

**Format v2.** The experimental v1 files used a different record layout.
The library rejects them on open. Keep those files and reimport the original
inputs into a new database. There is no automatic migration.

## Try it

Save a source file, then recover its exact bytes in a fresh process.

```sh
cargo build --release -p pliron-db --example snapshot
tool=target/release/examples/snapshot
id=$("$tool" example.pldb import input.plir)
"$tool" example.pldb show "$id"
"$tool" example.pldb show "$id" source | cmp - input.plir
```

If `ENGINE` points to the pliron-lsp dialect engine executable for this IR,
the following commands request a model and spans, then attach them to the
saved source. The engine and jq still buffer the document in this example.
The database importer reads the response incrementally.

```sh
jq -Rsc '{id:1, method:"analyze", params:{
    text:., text_hash:0, verify:"off", want_model:true, max_attr_len:1024
}}' input.plir | "$ENGINE" > analysis.plsp
"$tool" example.pldb index "$id" analysis.plsp
"$tool" example.pldb show "$id" at 0
"$tool" example.pldb show "$id" text 0
"$tool" example.pldb show "$id" line 1
```

When both inputs are available, `import input.plir analysis.plsp` does both
steps atomically. Keep the source and response paired. The importer checks
arena IDs and span bounds, but cannot prove that two files came from the
same compilation. It preserves any partial model the engine supplies.
Keep diagnostics and engine versions in the calling application.

## Import formats

| Input | Indexed information |
| --- | --- |
| `Database::import_source` | Exact lines and byte offsets, including CRLF and missing final newline |
| `import_model` or bare model JSON | Operations, regions, blocks, values, attributes, symbol names, locations, use and CFG edges |
| `import_with_spans` or engine analysis JSON | Model plus parser events, including whole operations and names, definitions, uses, types, attributes, keywords and braces |
| `pliron/model` result with `opRanges` | Model plus available operation ranges in the inspector's UTF-16 LSP encoding |

`import_json` and `index_json` accept a model, an analysis result, a
`pliron/model` result or a single response envelope, including the engine's
PLSP prefix. Pass the entire result to retain spans. A previously indexed
snapshot cannot be reindexed in place. A failed import or indexing attempt
rolls back its transaction. An old reader sees its original view until
reopened.

## Navigating the graph

```rust
use pliron_db::{EdgeKind, NodeId, Snapshot};

fn inspect(ir: &Snapshot) -> anyhow::Result<()> {
    for op in ir.operations_named("llvm.load")? {
        let id = NodeId::Operation(op?);
        if let Some(text) = ir.node_text(id)? {
            println!("{text}");
        }
        for value in ir.edges(id, EdgeKind::Operand)? {
            println!("defined under {:?}", ir.node(value?)?.parent);
        }
    }
    Ok(())
}
```

- `Database::snapshots()` lists IDs and counts. Open a consistent reader with
  `db.snapshot(id)` or use `Snapshot::open(path, id)` after closing the writer.
  `Database::list_snapshots(path)` enumerates an existing file read-only.
  `summary().root_node()` is absent for source-only snapshots.
- `NodeId` distinguishes operation, region, block, value and syntax arenas.
  IDs only have meaning within one snapshot. The first four keep the
  engine's zero-based numbering. Syntax IDs follow source order.
- `node(id)` returns local data, parent, optional span and optional name span.
  A value can be a result, block argument or detached value. Symbols are
  properties of operations. `lookup_symbol` returns every exact name match
  across scopes.
- `children` walks containment, grouped by relationship. `edges` selects one
  relationship and preserves repeated destinations and slot order.
  `children_page(id, None, 256)` returns up to 256 IDs and an optional
  continuation for the next page under the same parent.
  `edge(id, kind, slot)` seeks to a single slot. `uses(value)` is the reverse
  operand index. These queries avoid loading an entire adjacency list.
- `op`, `region`, `block` and `value` reconstruct the original protocol
  records for existing callers. This explicitly collects their lists.

### Source ranges

`SourceSpan` uses half-open UTF-8 byte offsets. Engine lines and scalar
columns start at one. LSP lines and UTF-16 columns start at zero.
The importer normalizes both against the stored source. A starting position
alone supplies no end offset, so `operation_span` and `operation_text` return
`None` when no complete span was supplied. The parser can include trailing
whitespace or omit a statement separator. Extraction preserves the exact
reported range.

`nodes_at_offset` returns covering nodes shortest first. `ops_on_line`
returns operations **starting** on a line. Use `text(span)` to collect a
slice or `write_text(span, writer)` to export a large range incrementally.

Syntax nodes describe occurrences. For example, an operand spelling has
a `RefersTo` edge to its value. A block label likewise references its block.
The engine provides brace locations without a region ID, so `RegionSyntax`
records the braces independently of the semantic region. For closed regions
the importer includes the closing brace. Unclosed regions retain the
engine's zero-length marker. Source containment groups syntax under the
nearest enclosing operation, region syntax, type or attribute.

An extracted operation may reference external SSA values, blocks, symbols
and outlined attributes. Parsing that fragment can require the enclosing
scope or explicit dependencies. The database does not recreate a live
pliron context. The original source remains available even if the engine
truncated a rendered attribute.

## Adding analysis results

```rust
use pliron_db::{Database, NodeId, SnapshotId};
use serde_json::json;

fn annotate(db: &Database, snapshot: SnapshotId, op: u32, block: u32) -> anyhow::Result<()> {
    db.annotate(snapshot, |a| {
        a.set(NodeId::Operation(op), "analysis.loop_depth", json!(3))?;
        a.link(NodeId::Operation(op), "analysis.loop_header", NodeId::Block(block))
    })?;
    let ir = db.snapshot(snapshot)?;
    for id in ir.nodes_with_property("analysis.loop_depth")? {
        println!("{:?}", ir.property(id?, "analysis.loop_depth")?);
    }
    Ok(())
}
```

Use qualified keys to distinguish producers. Property values are JSON.
`properties` enumerates a node's annotations. Named links are sets of
snapshot-local destinations. Read them with `links`, or retract annotations
with `remove` and `unlink`. The entire closure commits together. Use the
inspector catalog for relationships across snapshots and executions.

## Physical layout and limits

The redb file holds snapshot summaries, page directories, compressed data
and secondary indexes. Source lines and each node arena use independent
Zstandard pages targeting 64 KiB or 256 records. An oversized record gets
a page of its own. Each encoded record must be smaller than 64 MiB.
SHA-256 identifies identical pages across snapshots. Page equality does
not establish lineage.

The directory maps a snapshot, arena and first record to a page digest.
The reader verifies each decoded page and caches one page per arena.
The redb cache budget is 16 MiB. Memory also depends on the largest row,
open readers, active transactions and results retained by the caller.

Ordered edges, operation names, symbol names, source positions, reverse
uses, properties and links have separate indexes. Source lookup uses line
starts and a span index grouped by length. The importer sorts parser events
on disk, keeping only open scopes on a stack. After a batch of imports,
close readers and run `"$tool" example.pldb compact` to reclaim temporary
space. The structural indexes can take considerably more space than the text.

## Verification

Run `cargo test -p pliron-db`. For memory measurements, use
`/usr/bin/time -v` on the release example and measure the engine separately.

In one Linux arm64 run, indexing the Crabbit Sudoku module with 27,286
operations and 207,854 syntax nodes peaked at 23,496 KiB RSS. Its source
round-tripped byte for byte. The database for Sudoku and the smaller
Pure Rust AArch64 module occupied about 79 MiB before compaction and
30 MiB after. A separate synthetic model with 500,000 operations, one
position per line and no edges or spans peaked at 13,580 KiB on import
and 3,804 KiB reading line 499,999 in a fresh process. These observations
exclude dialect parsing and model generation.

## Compiler artifacts

A compiler can publish an ordinary snapshot database with two additional
tables. The compilation manifest records a fresh build ID, target, compiler
configuration, image names and SHA-256 digests. Its pass list preserves
execution order, host or device side, pass name, snapshot ID and printed IR
digest. A repeated pass and a reused snapshot are separate concepts.
Device metadata includes the SM architecture, entry points, original PTX
snapshot and digest. The optional PTX line map is compressed separately.

Call `Database::finish_compilation` once after importing the snapshots.
Pass sorted, nonoverlapping, half-open byte ranges relative to each machine
function. They point to operation IDs and one-based positions in the last
host snapshot. The writer validates references and writes the manifest and
compressed per-symbol ranges in one transaction. Close the database before
renaming it over the previous file on the same filesystem.

`artifact::Artifact::open` returns `None` for an ordinary snapshot archive.
An artifact reader keeps a read transaction alive so a replacement cannot
mix the previous manifest with new snapshots. Read summaries, individual
snapshots, machine ranges by symbol, or the PTX line map on demand. A new
open sees the replacement. This optional manifest has its own revision
and leaves the snapshot format unchanged.
