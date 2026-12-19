//! The program views on small functions built as an engine reports them.

use std::sync::Arc;

use pliron_lsp_protocol::{
    AttrInfo, BlockInfo, Model, OpInfo, RegionInfo, ValueDef, ValueInfo, op_traits,
};

use super::views::view;
use crate::render::Ir;

/// A model under construction: a module holding functions.
struct Builder {
    model: Model,
}

const I64: &str = "builtin.integer i64";
const I32: &str = "builtin.integer i32";
const I1: &str = "builtin.integer i1";
const PTR: &str = "llvm.ptr (0)";

impl Builder {
    fn new() -> Builder {
        let mut model = Model::default();
        model.ops.push(OpInfo {
            opid: "builtin.module".into(),
            regions: vec![0],
            symbol: Some("m".into()),
            traits: op_traits::SYMBOL | op_traits::SYMBOL_TABLE,
            ..Default::default()
        });
        model.regions.push(RegionInfo {
            parent_op: 0,
            blocks: vec![0],
        });
        model.blocks.push(BlockInfo {
            label: Some("top".into()),
            pos: None,
            region: 0,
            args: vec![],
            ops: vec![],
        });
        Builder { model }
    }

    /// A function `name`; returns its body region.
    fn func(&mut self, name: &str) -> u32 {
        let op = self.model.ops.len() as u32;
        let region = self.model.regions.len() as u32;
        self.model.ops.push(OpInfo {
            opid: "llvm.func".into(),
            parent_block: Some(0),
            regions: vec![region],
            symbol: Some(name.into()),
            traits: op_traits::SYMBOL,
            ..Default::default()
        });
        self.model.blocks[0].ops.push(op);
        self.model.regions.push(RegionInfo {
            parent_op: op,
            blocks: vec![],
        });
        region
    }

    /// A block of `region` with arguments of types `args`.
    fn block(&mut self, region: u32, label: &str, args: &[&str]) -> (u32, Vec<u32>) {
        let block = self.model.blocks.len() as u32;
        let values: Vec<u32> = args
            .iter()
            .enumerate()
            .map(|(index, ty)| {
                self.model.values.push(ValueInfo {
                    def: ValueDef::Arg {
                        block,
                        index: index as u32,
                    },
                    ty: ty.to_string(),
                    given_name: None,
                });
                self.model.values.len() as u32 - 1
            })
            .collect();
        self.model.blocks.push(BlockInfo {
            label: Some(label.into()),
            pos: None,
            region,
            args: values.clone(),
            ops: vec![],
        });
        self.model.regions[region as usize].blocks.push(block);
        (block, values)
    }

    /// An op in `block`; returns its result, if it has one.
    fn op(
        &mut self,
        block: u32,
        opid: &str,
        operands: &[u32],
        result: Option<&str>,
        attrs: &[(&str, &str)],
        successors: &[u32],
    ) -> u32 {
        let op = self.model.ops.len() as u32;
        let results = match result {
            Some(ty) => {
                self.model.values.push(ValueInfo {
                    def: ValueDef::Result { op, index: 0 },
                    ty: ty.into(),
                    given_name: None,
                });
                vec![self.model.values.len() as u32 - 1]
            }
            None => vec![],
        };
        self.model.ops.push(OpInfo {
            opid: opid.into(),
            parent_block: Some(block),
            results: results.clone(),
            operands: operands.to_vec(),
            successors: successors.to_vec(),
            attrs: attrs
                .iter()
                .map(|(k, t)| AttrInfo {
                    key: k.to_string(),
                    text: t.to_string(),
                    truncated: false,
                })
                .collect(),
            traits: if successors.is_empty() && !opid.ends_with("return") {
                0
            } else {
                op_traits::TERMINATOR
            },
            ..Default::default()
        });
        self.model.blocks[block as usize].ops.push(op);
        results.first().copied().unwrap_or(u32::MAX)
    }

    fn constant(&mut self, block: u32, value: i64, ty: &str) -> u32 {
        let bits = ty.rsplit(' ').next().unwrap_or("i64");
        self.op(
            block,
            "builtin.constant",
            &[],
            Some(ty),
            &[("builtin_constant_value", &format!("<{value}: {bits}>"))],
            &[],
        )
    }

    fn ir(self) -> Ir {
        let n = self.model.ops.len();
        Ir::new(Arc::new(String::new()), self.model, vec![None; n])
    }
}

/// `fn sum(arg0: ptr, arg1: i64)`: the sum of `arg1` i32s at `arg0`; with
/// `id` set, its ops carry ids, and the load of the bound sits in the loop
/// (`hoisted`: before it).
fn sum(hoisted: bool, ids: bool) -> Ir {
    let mut b = Builder::new();
    let f = b.func("sum");
    let (entry, args) = b.block(f, "entry", &[PTR, I64]);
    let (header, hargs) = b.block(f, "header", &[I64, I64]);
    let (body, _) = b.block(f, "body", &[]);
    let (exit, _) = b.block(f, "exit", &[]);
    let stamp = |n: u32| -> Vec<(&'static str, String)> {
        if ids {
            vec![("aarch64_op_id", n.to_string())]
        } else {
            vec![]
        }
    };
    let zero = b.constant(entry, 0, I64);
    let two = if hoisted {
        b.constant(entry, 2, I64)
    } else {
        u32::MAX
    };
    b.op(entry, "llvm.br", &[zero, zero], None, &[], &[header]);
    let (i, s) = (hargs[0], hargs[1]);
    let cmp = b.op(
        header,
        "llvm.icmp",
        &[i, args[1]],
        Some(I1),
        &[("llvm_icmp_predicate", "ULT")],
        &[],
    );
    b.op(
        header,
        "llvm.cond_br",
        &[cmp],
        None,
        &[("builtin_operand_segment_sizes", "[1, 0, 0]")],
        &[body, exit],
    );
    let two = if hoisted {
        two
    } else {
        b.constant(body, 2, I64)
    };
    let id = stamp(7);
    let attrs: Vec<(&str, &str)> = id.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut shl_attrs = vec![("llvm_integer_overflow_flags", "{nsw=false,nuw=false}")];
    shl_attrs.extend(attrs.iter().copied());
    let off = b.op(body, "llvm.shl", &[i, two], Some(I64), &shl_attrs, &[]);
    let p = b.op(
        body,
        "llvm.gep",
        &[args[0], off],
        Some(PTR),
        &[
            ("llvm_gep_src_elem_type", "builtin.integer i8"),
            ("llvm_gep_indices", "[OperandIdx(1)]"),
        ],
        &[],
    );
    let x = b.op(body, "llvm.load", &[p], Some(I32), &[], &[]);
    let s2 = b.op(body, "llvm.add", &[s, x], Some(I64), &[], &[]);
    let one = b.constant(body, 1, I64);
    let i2 = b.op(body, "llvm.add", &[i, one], Some(I64), &[], &[]);
    b.op(body, "llvm.br", &[i2, s2], None, &[], &[header]);
    b.op(exit, "llvm.return", &[s], None, &[], &[]);
    b.ir()
}

#[test]
fn a_counted_loop_reads_as_a_for() {
    let ir = sum(false, false);
    let code = view("code", &ir, None, None).text;
    assert_eq!(
        code,
        "fn sum(arg0: ptr, arg1: i64) {
    let mut s0 = 0;
    for i in 0..arg1 {  // ^header
        s0 += arg0[i];
    }
    return s0;
}
"
    );
}

#[test]
fn the_dataflow_view_writes_recurrences() {
    let ir = sum(false, false);
    let text = view("dataflow", &ir, None, None).text;
    assert!(text.contains("s0 ← 0\n"), "{text}");
    assert!(text.contains("for i in 0..arg1 {"), "{text}");
    assert!(text.contains("s0 ← arg0[i] + s0\n"), "{text}");
    assert!(text.contains("return s0"), "{text}");
}

#[test]
fn the_loops_view_summarizes_what_a_loop_does() {
    let ir = sum(false, false);
    let text = view("loops", &ir, None, None).text;
    assert!(text.contains("for i in 0..arg1 {"), "{text}");
    assert!(text.contains("reads   arg0[i]"), "{text}");
    // The add of the sum computes; the shift addresses; the counter controls.
    assert!(text.contains("compute 1 add"), "{text}");
    assert!(text.contains("address 1 shl"), "{text}");
    assert!(text.contains("control 1 add · 1 cmp"), "{text}");
}

#[test]
fn lines_say_what_ops_they_stand_for() {
    let ir = sum(false, false);
    let v = view("code", &ir, None, None);
    assert_eq!(v.lines.len(), v.text.lines().count());
    // The function and the loop open scopes.
    assert_eq!(v.lines[0].end, Some(7));
    assert_eq!(v.lines[2].end, Some(5));
}

#[test]
fn the_changes_view_follows_ops_by_their_ids() {
    let before = sum(false, true);
    let after = sum(false, true);
    let same = view("changes", &after, None, Some(&before)).text;
    assert_eq!(same, "// unchanged: sum\n");
    // The same shift, now out of the loop.
    let mut b = Builder::new();
    let f = b.func("sum");
    let (entry, args) = b.block(f, "entry", &[PTR, I64]);
    let (header, _) = b.block(f, "header", &[]);
    let (exit, _) = b.block(f, "exit", &[]);
    let two = b.constant(entry, 2, I64);
    b.op(
        entry,
        "llvm.shl",
        &[args[1], two],
        Some(I64),
        &[("aarch64_op_id", "7")],
        &[],
    );
    b.op(entry, "llvm.br", &[], None, &[], &[header]);
    let t = b.constant(header, 1, I1);
    b.op(
        header,
        "llvm.cond_br",
        &[t],
        None,
        &[("builtin_operand_segment_sizes", "[1, 0, 0]")],
        &[header, exit],
    );
    b.op(exit, "llvm.return", &[], None, &[], &[]);
    let hoisted = b.ir();
    let text = view("changes", &hoisted, None, Some(&before)).text;
    assert!(
        text.contains("hoisted 1 op from loop ^header into the function's top"),
        "{text}"
    );
}

#[test]
fn branches_that_share_an_arm_merge_into_one_condition() {
    // x = if a < n && b < n { 1 } else { 0 }
    let mut b = Builder::new();
    let f = b.func("both");
    let (entry, args) = b.block(f, "entry", &[I64, I64, I64]);
    let (second, _) = b.block(f, "second", &[]);
    let (yes, _) = b.block(f, "yes", &[]);
    let (no, _) = b.block(f, "no", &[]);
    let (merge, margs) = b.block(f, "merge", &[I64]);
    let c1 = b.op(
        entry,
        "llvm.icmp",
        &[args[0], args[2]],
        Some(I1),
        &[("llvm_icmp_predicate", "SLT")],
        &[],
    );
    b.op(
        entry,
        "llvm.cond_br",
        &[c1],
        None,
        &[("builtin_operand_segment_sizes", "[1, 0, 0]")],
        &[second, no],
    );
    let c2 = b.op(
        second,
        "llvm.icmp",
        &[args[1], args[2]],
        Some(I1),
        &[("llvm_icmp_predicate", "SLT")],
        &[],
    );
    b.op(
        second,
        "llvm.cond_br",
        &[c2],
        None,
        &[("builtin_operand_segment_sizes", "[1, 0, 0]")],
        &[yes, no],
    );
    let one = b.constant(yes, 1, I64);
    b.op(yes, "llvm.br", &[one], None, &[], &[merge]);
    let zero = b.constant(no, 0, I64);
    b.op(no, "llvm.br", &[zero], None, &[], &[merge]);
    b.op(merge, "llvm.return", &[margs[0]], None, &[], &[]);
    let ir = b.ir();
    let code = view("code", &ir, None, None).text;
    assert!(
        code.contains("let x0 = if arg0 < arg2 && arg1 < arg2 { 1 } else { 0 };"),
        "{code}"
    );
    let dataflow = view("dataflow", &ir, None, None).text;
    assert!(
        dataflow.contains("return if arg0 < arg2 && arg1 < arg2 { 1 } else { 0 }"),
        "{dataflow}"
    );
}
