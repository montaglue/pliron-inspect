//! A function's structure for the CFG view: its blocks with what they do (the
//! statements of the rebuilt code), its edges by kind, and its loop nest
//! with each loop's head. The view draws loops as nested clusters it can
//! collapse.

use serde::Serialize;

use super::code::{LoopHead, decompile, short_block_label};
use super::views::{FunctionEntry, function_entries, head_text};
use super::{Function, functions};
use crate::render::Ir;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Structure {
    pub functions: Vec<FunctionEntry>,
    /// The function shown: its symbol and name.
    pub symbol: Option<String>,
    pub name: String,
    pub signature: String,
    pub blocks: Vec<BlockNode>,
    pub edges: Vec<Edge>,
    pub loops: Vec<LoopNode>,
    /// Machine code: statements are instructions.
    pub machine: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockNode {
    /// `^bb6`.
    pub label: String,
    /// The block's full label in the IR.
    pub full_label: String,
    /// Its statements in the rebuilt code.
    pub lines: Vec<String>,
    /// How control leaves it: `if cond`, `return x`, ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<String>,
    pub ops: usize,
    /// The snapshot lines (1-based) of its ops.
    pub ir: Vec<u32>,
    /// The first snapshot line of each statement's ops (0: none).
    pub line_ir: Vec<u32>,
    /// Its innermost loop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub innermost: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct Edge {
    pub from: usize,
    pub to: usize,
    /// `jump`, `true` or `false` (the branch's condition holds or not),
    /// `back` (to a loop's header from inside it), `exit` (out of a loop).
    pub kind: &'static str,
}

#[derive(Debug, Serialize)]
pub struct LoopNode {
    pub header: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<usize>,
    pub depth: usize,
    /// `for l in 0..16`, `while c`, `loop`.
    pub head: String,
    pub blocks: Vec<usize>,
}

/// The structure of the function named `symbol` (else the one with the
/// most blocks).
pub fn structure(ir: &Ir, symbol: Option<&str>) -> Structure {
    let funcs = functions(ir);
    let entries = function_entries(ir, &funcs);
    let chosen: Option<&Function> = symbol
        .and_then(|s| funcs.iter().find(|f| f.symbol == s))
        .or_else(|| {
            funcs
                .iter()
                .max_by_key(|f| ir.model().regions[f.body as usize].blocks.len())
        });
    let Some(f) = chosen else {
        return Structure {
            functions: entries,
            symbol: None,
            name: String::new(),
            signature: String::new(),
            blocks: Vec::new(),
            edges: Vec::new(),
            loops: Vec::new(),
            machine: false,
        };
    };
    let mut s = function_structure(ir, f);
    s.functions = entries;
    s
}

/// The structure of every function, for the tree view.
pub fn outline(ir: &Ir) -> Vec<Structure> {
    functions(ir)
        .iter()
        .map(|f| function_structure(ir, f))
        .collect()
}

/// The structure of function `f` (without the list of functions).
fn function_structure(ir: &Ir, f: &Function) -> Structure {
    let code = decompile(ir, f);
    let cfg = &code.cfg;
    let model = ir.model();
    let blocks: Vec<BlockNode> = (0..cfg.len())
        .map(|b| {
            let full = ir.block_label(cfg.blocks[b]);
            let ops = &model.blocks[cfg.blocks[b] as usize].ops;
            let mut lines_ir: Vec<u32> = ops.iter().filter_map(|&op| ir.op_line(op)).collect();
            lines_ir.sort_unstable();
            lines_ir.dedup();
            BlockNode {
                label: short_block_label(&full),
                full_label: full,
                lines: code.blocks[b]
                    .lines
                    .iter()
                    .map(|(t, _)| t.clone())
                    .collect(),
                line_ir: code.blocks[b]
                    .lines
                    .iter()
                    .map(|(_, ops)| {
                        ops.iter()
                            .filter_map(|&op| ir.op_line(op))
                            .min()
                            .unwrap_or(0)
                    })
                    .collect(),
                exit: code.blocks[b].exit.clone(),
                ops: ops.len(),
                ir: lines_ir,
                innermost: cfg.innermost[b],
            }
        })
        .collect();
    let mut edges = Vec::new();
    for b in 0..cfg.len() {
        let term = model.blocks[cfg.blocks[b] as usize].ops.last();
        let targets: Vec<usize> = term
            .map(|&t| {
                model.ops[t as usize]
                    .successors
                    .iter()
                    .filter_map(|s| cfg.blocks.iter().position(|x| x == s))
                    .collect()
            })
            .unwrap_or_default();
        for (k, &to) in targets.iter().enumerate() {
            let back = cfg
                .loop_headed_by(to)
                .is_some_and(|l| cfg.loops[l].contains(b));
            let exit = cfg.loops_of(b).iter().any(|&l| !cfg.loops[l].contains(to));
            let kind = if back {
                "back"
            } else if exit {
                "exit"
            } else if targets.len() == 2 && targets[0] != targets[1] {
                if k == 0 { "true" } else { "false" }
            } else {
                "jump"
            };
            edges.push(Edge { from: b, to, kind });
        }
    }
    let loops = cfg
        .loops
        .iter()
        .enumerate()
        .map(|(l, lp)| LoopNode {
            header: lp.header,
            parent: lp.parent,
            depth: lp.depth,
            head: match &code.heads[l] {
                LoopHead::While(c) if c.print().is_empty() => "while …".to_string(),
                head => head_text(head),
            },
            blocks: lp.blocks().collect(),
        })
        .collect();
    Structure {
        functions: Vec::new(),
        symbol: Some(f.symbol.clone()),
        name: code.name.clone(),
        signature: code.signature.clone(),
        blocks,
        edges,
        loops,
        machine: code.machine,
    }
}
