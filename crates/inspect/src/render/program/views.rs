//! The program views: text documents that show a snapshot above the level
//! of its ops. Each line says which IR lines it stands for, so a profile
//! can heat it and the Text view can show its IR.

use std::collections::HashSet;

use serde::Serialize;

use super::code::{FunctionCode, LoopHead, Stmt, decompile, short_block_label, summary};
use super::{Function, functions, sem};
use crate::render::Ir;

/// A program view of a snapshot.
#[derive(Debug, Serialize)]
pub struct ProgramView {
    /// The snapshot's functions, for choosing one.
    pub functions: Vec<FunctionEntry>,
    pub text: String,
    /// One per line of `text`.
    pub lines: Vec<LineInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionEntry {
    pub symbol: String,
    /// Demangled.
    pub name: String,
    /// The snapshot lines its IR spans.
    pub first_line: Option<u32>,
    pub last_line: Option<u32>,
    pub blocks: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct LineInfo {
    /// The snapshot lines (1-based) of the ops the line stands for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ir: Vec<u32>,
    /// For a line opening a scope (a function, loop or `if`): the line
    /// (1-based) closing it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<u32>,
}

/// Lines of a view being written.
pub struct Writer<'a> {
    ir: &'a Ir,
    text: String,
    lines: Vec<LineInfo>,
    /// The ops some line stands for.
    written: HashSet<u32>,
}

impl<'a> Writer<'a> {
    pub fn new(ir: &'a Ir) -> Self {
        Writer {
            ir,
            text: String::new(),
            lines: Vec::new(),
            written: HashSet::new(),
        }
    }

    /// Write a line standing for `ops`; returns its index.
    pub fn line(&mut self, indent: usize, text: &str, ops: &[u32]) -> usize {
        for _ in 0..indent {
            self.text.push_str("    ");
        }
        self.text.push_str(text);
        self.text.push('\n');
        self.written.extend(ops.iter().copied());
        let mut ir: Vec<u32> = ops.iter().filter_map(|&op| self.ir.op_line(op)).collect();
        ir.sort_unstable();
        ir.dedup();
        self.lines.push(LineInfo { ir, end: None });
        self.lines.len() - 1
    }

    /// Give the ops of `cfg`'s blocks no line stands for to the line of the
    /// scope holding them: its innermost loop's (`loop_lines`, by loop), else
    /// the function's (`function_line`). Then a scope's lines add up to all
    /// of its code.
    pub fn attribute_rest(
        &mut self,
        cfg: &super::Cfg,
        loop_lines: &[Option<usize>],
        function_line: usize,
    ) {
        let model = self.ir.model();
        for b in 0..cfg.len() {
            let line = cfg
                .loops_of(b)
                .into_iter()
                .find_map(|l| loop_lines.get(l).copied().flatten())
                .unwrap_or(function_line);
            let rest: Vec<u32> = model.blocks[cfg.blocks[b] as usize]
                .ops
                .iter()
                .copied()
                .filter(|op| !self.written.contains(op))
                .filter_map(|op| self.ir.op_line(op))
                .collect();
            let info = &mut self.lines[line];
            info.ir.extend(rest);
            info.ir.sort_unstable();
            info.ir.dedup();
        }
    }

    /// Mark line `open` as opening a scope that ends at the last line.
    pub fn close(&mut self, open: usize) {
        self.lines[open].end = Some(self.lines.len() as u32);
    }

    pub fn finish(self) -> (String, Vec<LineInfo>) {
        (self.text, self.lines)
    }
}

pub fn function_entries(ir: &Ir, funcs: &[Function]) -> Vec<FunctionEntry> {
    funcs
        .iter()
        .map(|f| {
            let lines: Vec<u32> = ir
                .model()
                .regions
                .get(f.body as usize)
                .map(|r| {
                    r.blocks
                        .iter()
                        .flat_map(|&b| ir.model().blocks[b as usize].ops.iter())
                        .filter_map(|&op| ir.op_line(op))
                        .collect()
                })
                .unwrap_or_default();
            FunctionEntry {
                symbol: f.symbol.clone(),
                name: sem::demangle(&f.symbol),
                first_line: ir.op_line(f.op),
                last_line: lines.iter().max().copied(),
                blocks: ir.model().regions[f.body as usize].blocks.len(),
            }
        })
        .collect()
}

/// Program view `name` of `ir`: `code`, `loops`, `dataflow`, or `changes`
/// (against `before`, the snapshot before), of the function named `symbol`
/// or of all.
pub fn view(name: &str, ir: &Ir, symbol: Option<&str>, before: Option<&Ir>) -> ProgramView {
    match name {
        "code" => code_view(ir, symbol),
        "loops" => summary_view(ir, symbol, summary::Kind::Loops),
        "dataflow" => summary_view(ir, symbol, summary::Kind::Dataflow),
        "changes" => super::changes::changes_view(ir, before, symbol),
        other => ProgramView {
            functions: function_entries(ir, &functions(ir)),
            text: String::new(),
            lines: Vec::new(),
            note: Some(format!("No program view {other}.")),
        },
    }
}

/// The functions to show: the one named `symbol`, or all.
pub fn chosen<'f>(funcs: &'f [Function], symbol: Option<&str>) -> Vec<&'f Function> {
    match symbol {
        Some(s) if funcs.iter().any(|f| f.symbol == s) => {
            funcs.iter().filter(|f| f.symbol == s).collect()
        }
        _ => funcs.iter().collect(),
    }
}

/// The **code** view: each function rebuilt as structured code.
pub fn code_view(ir: &Ir, symbol: Option<&str>) -> ProgramView {
    let funcs = functions(ir);
    let mut w = Writer::new(ir);
    for (k, f) in chosen(&funcs, symbol).into_iter().enumerate() {
        if k > 0 {
            w.line(0, "", &[]);
        }
        let code = decompile(ir, f);
        write_function(&mut w, ir, &code);
    }
    let (text, lines) = w.finish();
    ProgramView {
        functions: function_entries(ir, &funcs),
        text,
        lines,
        note: None,
    }
}

/// The **loops** and **dataflow** views.
pub fn summary_view(ir: &Ir, symbol: Option<&str>, kind: summary::Kind) -> ProgramView {
    let funcs = functions(ir);
    let mut w = Writer::new(ir);
    for (k, f) in chosen(&funcs, symbol).into_iter().enumerate() {
        if k > 0 {
            w.line(0, "", &[]);
        }
        summary::write(&mut w, ir, f, kind);
    }
    let (text, lines) = w.finish();
    ProgramView {
        functions: function_entries(ir, &funcs),
        text,
        lines,
        note: None,
    }
}

pub fn write_function(w: &mut Writer, ir: &Ir, code: &FunctionCode) {
    let open = w.line(0, &format!("{} {{", code.signature), &[code.op]);
    let labels = referenced_labels(&code.body);
    let ctx = PrintCtx {
        ir,
        code,
        labels: &labels,
        loop_lines: std::cell::RefCell::new(vec![None; code.cfg.loops.len()]),
    };
    write_stmts(w, &ctx, &code.body, 1);
    w.line(0, "}", &[]);
    w.close(open);
    w.attribute_rest(&code.cfg, &ctx.loop_lines.borrow(), open);
}

struct PrintCtx<'a> {
    ir: &'a Ir,
    code: &'a FunctionCode,
    /// Loop labels `break` and `continue` name.
    labels: &'a HashSet<String>,
    /// The line of each loop's head.
    loop_lines: std::cell::RefCell<Vec<Option<usize>>>,
}

fn referenced_labels(stmts: &[Stmt]) -> HashSet<String> {
    let mut out = HashSet::new();
    fn walk(stmts: &[Stmt], out: &mut HashSet<String>) {
        for s in stmts {
            match s {
                Stmt::Line { text, .. } => {
                    for word in ["break '", "continue '"] {
                        if let Some(rest) = text.strip_prefix(word) {
                            out.insert(format!("'{}", rest.trim_end_matches(';')));
                        }
                    }
                }
                Stmt::If { then, els, .. } => {
                    walk(then, out);
                    walk(els, out);
                }
                Stmt::Loop { body, .. } => walk(body, out),
                Stmt::Label { .. } => {}
            }
        }
    }
    walk(stmts, &mut out);
    out
}

fn write_stmts(w: &mut Writer, ctx: &PrintCtx, stmts: &[Stmt], indent: usize) {
    for s in stmts {
        match s {
            Stmt::Line { text, ops } => {
                w.line(indent, text, ops);
            }
            Stmt::Label { block } => {
                if ctx.code.goto_targets.contains(block) {
                    let label = ctx.ir.block_label(ctx.code.cfg.blocks[*block]);
                    w.line(
                        indent.saturating_sub(1),
                        &format!("{}:", short_block_label(&label)),
                        &[],
                    );
                }
            }
            Stmt::If {
                cond,
                ops,
                then,
                els,
            } => write_if(
                w,
                ctx,
                &format!("if {} {{", cond.print()),
                ops,
                then,
                els,
                indent,
            ),
            Stmt::Loop {
                head,
                ops,
                body,
                index,
            } => {
                let header = ctx.code.cfg.loops[*index].header;
                let block = short_block_label(&ctx.ir.block_label(ctx.code.cfg.blocks[header]));
                let label = format!("'{}", block.trim_start_matches('^'));
                let prefix = if ctx.labels.contains(&label) {
                    format!("{label}: ")
                } else {
                    String::new()
                };
                let text = format!("{prefix}{} {{  // {block}", head_text(head));
                let open = w.line(indent, &text, ops);
                ctx.loop_lines.borrow_mut()[*index] = Some(open);
                write_stmts(w, ctx, body, indent + 1);
                w.line(indent, "}", &[]);
                w.close(open);
            }
        }
    }
}

fn write_if(
    w: &mut Writer,
    ctx: &PrintCtx,
    head: &str,
    ops: &[u32],
    then: &[Stmt],
    els: &[Stmt],
    indent: usize,
) {
    let open = w.line(indent, head, ops);
    write_stmts(w, ctx, then, indent + 1);
    let real_els: Vec<&Stmt> = els
        .iter()
        .filter(|s| !matches!(s, Stmt::Label { block } if !ctx.code.goto_targets.contains(block)))
        .collect();
    match real_els.as_slice() {
        [] => {
            w.line(indent, "}", &[]);
            w.close(open);
        }
        [
            Stmt::If {
                cond,
                ops,
                then,
                els,
            },
        ] => {
            w.close(open);
            // `} else if c {` closes the first arm and opens the next.
            let text = format!("}} else if {} {{", cond.print());
            write_if_continued(w, ctx, &text, ops, then, els, indent);
        }
        _ => {
            w.close(open);
            let mid = w.line(indent, "} else {", &[]);
            write_stmts(w, ctx, els, indent + 1);
            w.line(indent, "}", &[]);
            w.close(mid);
        }
    }
}

fn write_if_continued(
    w: &mut Writer,
    ctx: &PrintCtx,
    head: &str,
    ops: &[u32],
    then: &[Stmt],
    els: &[Stmt],
    indent: usize,
) {
    write_if(w, ctx, head, ops, then, els, indent);
}

pub fn head_text(head: &LoopHead) -> String {
    match head {
        LoopHead::For {
            var,
            from,
            to,
            step,
            inclusive,
        } => {
            let range = format!(
                "{}{}{}",
                from.print(),
                if *inclusive { "..=" } else { ".." },
                to.print()
            );
            if *step == 1 {
                format!("for {var} in {range}")
            } else {
                format!("for {var} in ({range}).step_by({step})")
            }
        }
        LoopHead::While(cond) => format!("while {}", cond.print()),
        LoopHead::Loop => "loop".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{LspPosition, LspRange};
    use pliron_lsp_protocol::Model;

    /// Prints the views of a snapshot from an engine's dumped analysis
    /// (its model and spans): `PROGRAM_VIEW_IR=snapshot.plir
    /// PROGRAM_VIEW_MODEL=analysis.json PROGRAM_VIEW=code cargo test
    /// print_a_dumped_snapshot -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn print_a_dumped_snapshot() {
        let ir_path = std::env::var("PROGRAM_VIEW_IR").expect("PROGRAM_VIEW_IR");
        let model_path = std::env::var("PROGRAM_VIEW_MODEL").expect("PROGRAM_VIEW_MODEL");
        let ir = load(&ir_path, &model_path);
        let symbol = std::env::var("PROGRAM_VIEW_FUNCTION").ok();
        let symbol = symbol.as_deref().and_then(|s| {
            functions(&ir)
                .into_iter()
                .find(|f| f.symbol.contains(s))
                .map(|f| f.symbol)
        });
        let before = std::env::var("PROGRAM_VIEW_BEFORE")
            .ok()
            .map(|prefix| load(&format!("{prefix}.plir"), &format!("{prefix}.model.json")));
        let start = std::time::Instant::now();
        let name = std::env::var("PROGRAM_VIEW").unwrap_or_else(|_| "code".into());
        let view = view(&name, &ir, symbol.as_deref(), before.as_ref());
        eprintln!("{} lines in {:?}", view.lines.len(), start.elapsed());
        print!("{}", view.text);
        if let Some(note) = view.note {
            println!("note: {note}");
        }
    }

    /// A snapshot and the engine's dumped analysis of it, as an [Ir].
    fn load(ir_path: &str, model_path: &str) -> Ir {
        let text = std::fs::read_to_string(ir_path).unwrap();
        let dump: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(model_path).unwrap()).unwrap();
        let result = &dump["result"];
        let model: Model = serde_json::from_value(result["model"].clone()).unwrap();
        let mut op_ranges: Vec<Option<LspRange>> = vec![None; model.ops.len()];
        for span in result["spans"].as_array().unwrap() {
            if span["kind"]["kind"] == "op" {
                let op = span["kind"]["op"].as_u64().unwrap() as usize;
                let pos = |p: &serde_json::Value| LspPosition {
                    line: p["line"].as_u64().unwrap() as u32 - 1,
                    character: p["column"].as_u64().unwrap() as u32 - 1,
                };
                op_ranges[op] = Some(LspRange {
                    start: pos(&span["start"]),
                    end: pos(&span["end"]),
                });
            }
        }
        Ir::new(std::sync::Arc::new(text), model, op_ranges)
    }
}
