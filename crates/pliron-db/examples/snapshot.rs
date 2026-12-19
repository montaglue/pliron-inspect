//! Small command-line client for exercising the storage API on engine output.
use std::{fs::File, path::PathBuf};

use anyhow::Result;
use clap::{Parser, Subcommand};
use pliron_db::{Database, Snapshot, SnapshotId, SourceSpan};

#[derive(Parser)]
struct Args {
    database: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Reclaim space used by temporary indexes after importing.
    Compact,
    /// Append source, optionally with a model or engine response.
    Import {
        source: PathBuf,
        model: Option<PathBuf>,
    },
    /// Index an existing source-only snapshot.
    Index { snapshot: u64, model: PathBuf },
    /// Show counts, or query a particular record or index.
    Show {
        snapshot: u64,
        #[command(subcommand)]
        query: Option<Query>,
    },
}

#[derive(Subcommand)]
enum Query {
    Line {
        number: u32,
    },
    Symbol {
        name: String,
    },
    Op {
        id: u32,
    },
    /// Emit the original source without buffering it in memory.
    Source,
    /// Print the exact source slice for an operation.
    Text {
        id: u32,
    },
    /// Show the nodes covering a UTF-8 byte offset, innermost first.
    At {
        byte: u64,
    },
    Uses {
        value: u32,
    },
}

fn main() -> Result<()> {
    let args = Args::parse();
    match args.command {
        Command::Compact => Database::open(args.database)?.compact()?,
        Command::Import { source, model } => {
            let source = File::open(source)?;
            let db = Database::open(args.database)?;
            let id = match model {
                Some(path) => db.import_json(source, File::open(path)?)?,
                None => db.import_source(source)?,
            };
            println!("{}", id.0);
        }
        Command::Index { snapshot, model } => {
            Database::open(args.database)?.index_json(SnapshotId(snapshot), File::open(model)?)?
        }
        Command::Show { snapshot, query } => {
            let ir = Snapshot::open(args.database, SnapshotId(snapshot))?;
            match query {
                None => println!("{:#?}", ir.summary()),
                Some(Query::Line { number }) => {
                    print!("{}", ir.line(number)?);
                    for id in ir.ops_on_line(number)? {
                        let id = id?;
                        println!("op {id}: {}", ir.op(id)?.opid);
                    }
                }
                Some(Query::Symbol { name }) => {
                    for id in ir.lookup_symbol(&name)? {
                        let id = id?;
                        println!("op {id}: {}", ir.op(id)?.opid);
                    }
                }
                Some(Query::Source) => ir.write_text(
                    SourceSpan {
                        start: 0,
                        end: ir.summary().bytes,
                    },
                    std::io::stdout().lock(),
                )?,
                Some(Query::Text { id }) => {
                    let span = ir
                        .operation_span(id)?
                        .ok_or_else(|| anyhow::anyhow!("operation {id} has no recorded span"))?;
                    ir.write_text(span, std::io::stdout().lock())?;
                }
                Some(Query::At { byte }) => {
                    for id in ir.nodes_at_offset(byte)? {
                        let node = ir.node(id)?;
                        println!("{id:?} {:?} {:?}", node.span, node.kind);
                    }
                }
                Some(Query::Op { id }) => println!("{:#?}", ir.op(id)?),
                Some(Query::Uses { value }) => {
                    println!("definition: {:?}", ir.value(value)?.def);
                    for usage in ir.uses(value)? {
                        println!("{:?}", usage?);
                    }
                }
            }
        }
    }
    Ok(())
}
