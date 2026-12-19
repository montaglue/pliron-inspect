//! What ops mean, as far as the program views need: arithmetic,
//! comparisons, memory, calls and control flow. Ops are read by their name
//! after the dialect (`llvm.add`, `mir.add` and `aarch64.add` all add) and
//! by their attributes; an op that is none of these is shown as itself.

use pliron_lsp_protocol::OpInfo;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    /// The high half of a full product.
    MulHigh,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
            BinOp::And => "&",
            BinOp::Or => "|",
            BinOp::Xor => "^",
            BinOp::Shl => "<<",
            BinOp::Shr => ">>",
            BinOp::MulHigh => "*hi",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    pub fn symbol(self) -> &'static str {
        match self {
            CmpOp::Eq => "==",
            CmpOp::Ne => "!=",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
        }
    }

    pub fn negate(self) -> CmpOp {
        match self {
            CmpOp::Eq => CmpOp::Ne,
            CmpOp::Ne => CmpOp::Eq,
            CmpOp::Lt => CmpOp::Ge,
            CmpOp::Le => CmpOp::Gt,
            CmpOp::Gt => CmpOp::Le,
            CmpOp::Ge => CmpOp::Lt,
        }
    }

    /// The comparison with its operands swapped.
    pub fn swap(self) -> CmpOp {
        match self {
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Le => CmpOp::Ge,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Ge => CmpOp::Le,
            other => other,
        }
    }

    /// An LLVM-style predicate (`ULT`, `sge`, `oeq`, ...), signedness and
    /// ordering dropped.
    fn from_predicate(predicate: &str) -> Option<CmpOp> {
        let p = predicate.trim().to_ascii_lowercase();
        let core = p
            .strip_prefix('u')
            .or_else(|| p.strip_prefix('s'))
            .or_else(|| p.strip_prefix('o'))
            .unwrap_or(&p);
        Some(match core {
            "eq" => CmpOp::Eq,
            "ne" => CmpOp::Ne,
            "lt" => CmpOp::Lt,
            "le" => CmpOp::Le,
            "gt" => CmpOp::Gt,
            "ge" => CmpOp::Ge,
            _ => return None,
        })
    }

    /// An AArch64 condition code after `cmp a, b`.
    pub fn from_condition(cond: &str) -> Option<CmpOp> {
        Some(match cond.trim() {
            "eq" => CmpOp::Eq,
            "ne" => CmpOp::Ne,
            "lo" | "cc" | "lt" | "mi" => CmpOp::Lt,
            "ls" | "le" => CmpOp::Le,
            "hi" | "gt" => CmpOp::Gt,
            "hs" | "cs" | "ge" | "pl" => CmpOp::Ge,
            _ => return None,
        })
    }
}

/// What an op with SSA operands and results means.
#[derive(Clone, Debug, PartialEq)]
pub enum Sem {
    /// A constant, as written.
    Const(String),
    /// An undefined value (`undef`, `poison`).
    Undef,
    Binary(BinOp),
    Cmp(CmpOp),
    /// A value converted to another type, shown as the value itself.
    Cast,
    Select,
    /// A load from operand 0.
    Load,
    /// A store of operand `value` to operand `ptr`.
    Store {
        value: usize,
        ptr: usize,
    },
    /// Address arithmetic: operand 0 plus indices into `elem`.
    Gep {
        elem: String,
        indices: Vec<GepIndex>,
    },
    /// Operand 0 advanced by operand 1 elements of the pointee.
    PtrOffset,
    /// A stack slot for one `elem` (`None`: of unknown type).
    Alloca {
        elem: Option<String>,
    },
    InsertValue {
        indices: Vec<u64>,
    },
    ExtractValue {
        indices: Vec<u64>,
    },
    Call {
        callee: Option<String>,
    },
    /// The address of a global symbol.
    AddressOf {
        symbol: String,
    },
    Br,
    /// A conditional branch: operand 0 is the condition, then the operands
    /// passed to each successor in turn.
    CondBr,
    Return,
    Unreachable,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GepIndex {
    Const(i64),
    Operand(usize),
}

/// The name of op `opid` after its dialect (`llvm.add` → `add`).
pub fn base_name(opid: &str) -> &str {
    opid.rsplit_once('.').map_or(opid, |(_, name)| name)
}

/// The text of attribute `suffix` of `op`: the attribute whose key is
/// `<dialect>_<suffix>` (the dialect's prefix varies).
pub fn attr<'a>(op: &'a OpInfo, suffix: &str) -> Option<&'a str> {
    op.attrs
        .iter()
        .find(|a| {
            a.key == suffix
                || a.key
                    .strip_suffix(suffix)
                    .is_some_and(|prefix| prefix.ends_with('_'))
        })
        .map(|a| a.text.as_str())
}

pub fn sem(op: &OpInfo) -> Sem {
    let name = base_name(&op.opid);
    match name {
        "constant" => Sem::Const(
            attr(op, "constant_value")
                .or_else(|| attr(op, "value"))
                .map(constant_text)
                .unwrap_or_else(|| "?".into()),
        ),
        "undef" | "poison" | "zero" | "zeroinitializer" if op.operands.is_empty() => {
            if name == "zero" || name == "zeroinitializer" {
                Sem::Const("0".into())
            } else {
                Sem::Undef
            }
        }
        "add" | "fadd" => Sem::Binary(BinOp::Add),
        "sub" | "fsub" => Sem::Binary(BinOp::Sub),
        "mul" | "fmul" => Sem::Binary(BinOp::Mul),
        "udiv" | "sdiv" | "div" | "fdiv" => Sem::Binary(BinOp::Div),
        "urem" | "srem" | "rem" | "frem" => Sem::Binary(BinOp::Rem),
        "and" | "bitand" => Sem::Binary(BinOp::And),
        "or" | "bitor" => Sem::Binary(BinOp::Or),
        "xor" | "bitxor" => Sem::Binary(BinOp::Xor),
        "shl" => Sem::Binary(BinOp::Shl),
        "lshr" | "ashr" | "shr" => Sem::Binary(BinOp::Shr),
        "umulh" | "smulh" => Sem::Binary(BinOp::MulHigh),
        "icmp" | "fcmp" | "cmp" => attr(op, "predicate")
            .and_then(CmpOp::from_predicate)
            .map_or(Sem::Other, Sem::Cmp),
        "eq" => Sem::Cmp(CmpOp::Eq),
        "ne" => Sem::Cmp(CmpOp::Ne),
        "lt" => Sem::Cmp(CmpOp::Lt),
        "le" => Sem::Cmp(CmpOp::Le),
        "gt" => Sem::Cmp(CmpOp::Gt),
        "ge" => Sem::Cmp(CmpOp::Ge),
        "bitcast" | "zext" | "sext" | "trunc" | "ptrtoint" | "inttoptr" | "cast" | "fpext"
        | "fptrunc" | "addrspacecast" | "freeze" => Sem::Cast,
        "select" => Sem::Select,
        "load" => Sem::Load,
        // llvm.store takes (value, ptr); MIR's store the pointer first.
        "store" if op.opid.starts_with("mir.") => Sem::Store { value: 1, ptr: 0 },
        "store" => Sem::Store { value: 0, ptr: 1 },
        "gep" | "getelementptr" => Sem::Gep {
            elem: attr(op, "src_elem_type").unwrap_or("").to_string(),
            indices: attr(op, "gep_indices")
                .or_else(|| attr(op, "indices"))
                .map(gep_indices)
                .unwrap_or_else(|| (1..op.operands.len()).map(GepIndex::Operand).collect()),
        },
        "ptr_offset" | "offset" => Sem::PtrOffset,
        "alloca" => Sem::Alloca {
            elem: attr(op, "element_type")
                .or_else(|| attr(op, "elem_type"))
                .map(String::from),
        },
        "insert_value" | "insertvalue" => Sem::InsertValue {
            indices: attr(op, "indices").map(numbers).unwrap_or_default(),
        },
        "extract_value" | "extractvalue" => Sem::ExtractValue {
            indices: attr(op, "indices").map(numbers).unwrap_or_default(),
        },
        "call" => Sem::Call {
            callee: attr(op, "callee").map(symbol_text),
        },
        "addressof" | "address_of" | "func_addr" => Sem::AddressOf {
            symbol: attr(op, "global_name")
                .or_else(|| attr(op, "callee"))
                .or_else(|| attr(op, "symbol"))
                .map_or_else(|| "?".to_string(), symbol_text),
        },
        "br" | "goto" if op.successors.len() == 1 => Sem::Br,
        "cond_br" | "condbr" if op.successors.len() == 2 => Sem::CondBr,
        "return" | "ret" if op.successors.is_empty() => Sem::Return,
        "unreachable" => Sem::Unreachable,
        _ => Sem::Other,
    }
}

/// A symbol attribute as the bare symbol: `builtin.string "f"`, `"f"`,
/// `@f` → `f`.
pub fn symbol_text(text: &str) -> String {
    text.trim()
        .trim_start_matches("builtin.string")
        .trim()
        .trim_matches('"')
        .trim_start_matches('@')
        .to_string()
}

/// How many operands a conditional branch passes to each successor, from
/// its segment sizes (`[1, a, b]`) or else split evenly.
pub fn cond_br_segments(op: &OpInfo) -> (usize, usize) {
    if let Some(sizes) = attr(op, "operand_segment_sizes").map(numbers)
        && sizes.len() == 3
    {
        return (sizes[1] as usize, sizes[2] as usize);
    }
    let rest = op.operands.len().saturating_sub(1);
    (rest / 2, rest - rest / 2)
}

/// A constant attribute as a literal: `<16: i64>` → `16`, `true`, ...
pub fn constant_text(text: &str) -> String {
    let t = text.trim();
    let inner = t
        .strip_prefix("builtin.integer")
        .map(str::trim)
        .unwrap_or(t);
    let inner = inner.trim_start_matches('<').trim_end_matches('>');
    match inner.split_once(':') {
        Some((value, ty)) => {
            let value = value.trim();
            let ty = ty.trim();
            if ty == "i1" {
                match value {
                    "1" | "-1" => "true".into(),
                    "0" => "false".into(),
                    other => other.into(),
                }
            } else {
                value.trim_start_matches('<').to_string()
            }
        }
        None => inner.to_string(),
    }
}

/// The numbers in a list attribute: `[1, 0, 1]` → `[1, 0, 1]`.
pub fn numbers(text: &str) -> Vec<u64> {
    text.split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect()
}

fn gep_indices(text: &str) -> Vec<GepIndex> {
    text.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|item| {
            if let Some(rest) = item.strip_prefix("OperandIdx(") {
                rest.trim_end_matches(')')
                    .trim()
                    .parse()
                    .ok()
                    .map(GepIndex::Operand)
            } else if let Some(rest) = item.strip_prefix("Constant(") {
                rest.trim_end_matches(')')
                    .trim()
                    .parse()
                    .ok()
                    .map(GepIndex::Const)
            } else {
                item.parse().ok().map(GepIndex::Const)
            }
        })
        .collect()
}

/// A type as written in Rust where it has a short form: `builtin.integer
/// i32` → `i32`, `llvm.ptr (0)` → `ptr`, `llvm.array [256 x builtin.integer
/// i32]` → `[i32; 256]`.
pub fn short_type(ty: &str) -> String {
    let t = ty.trim();
    if let Some(int) = t.strip_prefix("builtin.integer") {
        let int = int.trim();
        return match int.strip_prefix("ui") {
            Some(bits) => format!("u{bits}"),
            None => match int.strip_prefix("si") {
                Some(bits) => format!("i{bits}"),
                None => int.to_string(),
            },
        };
    }
    if t.starts_with("llvm.ptr") || t.starts_with("mir.ptr") || t == "ptr" {
        return "ptr".into();
    }
    if let Some(array) = t.strip_prefix("llvm.array") {
        let body = array.trim().trim_start_matches('[').trim_end_matches(']');
        if let Some((count, elem)) = body.split_once(" x ") {
            return format!("[{}; {}]", short_type(elem), count.trim());
        }
    }
    if t.starts_with("llvm.struct") {
        return "struct".into();
    }
    if t.starts_with("builtin.fp32") || t == "f32" {
        return "f32".into();
    }
    if t.starts_with("builtin.fp64") || t == "f64" {
        return "f64".into();
    }
    t.rsplit('.').next().unwrap_or(t).to_string()
}

/// The size in bytes of a value of type `ty`, where it is known.
pub fn size_of(ty: &str) -> Option<u64> {
    let t = ty.trim();
    if let Some(int) = t.strip_prefix("builtin.integer") {
        let bits: u64 = int
            .trim()
            .trim_start_matches(|c: char| c.is_ascii_alphabetic())
            .parse()
            .ok()?;
        return Some(bits.div_ceil(8).max(1));
    }
    if t.starts_with("llvm.ptr") || t.starts_with("mir.ptr") {
        return Some(8);
    }
    if t.starts_with("builtin.fp32") {
        return Some(4);
    }
    if t.starts_with("builtin.fp64") {
        return Some(8);
    }
    if let Some(array) = t.strip_prefix("llvm.array") {
        let body = array.trim().trim_start_matches('[').trim_end_matches(']');
        let (count, elem) = body.split_once(" x ")?;
        return Some(count.trim().parse::<u64>().ok()? * size_of(elem)?);
    }
    None
}

/// The element type of an array type, with the array's length.
pub fn array_elem(ty: &str) -> Option<(String, u64)> {
    let body = ty.trim().strip_prefix("llvm.array")?.trim();
    let body = body.trim_start_matches('[').trim_end_matches(']');
    let (count, elem) = body.split_once(" x ")?;
    Some((elem.trim().to_string(), count.trim().parse().ok()?))
}

/// A symbol as people know it: Rust symbols demangled without their hash
/// (`_RNvCs..._14gemm_tiled_cpu6kernel` → `gemm_tiled_cpu::kernel`).
pub fn demangle(symbol: &str) -> String {
    match rustc_demangle::try_demangle(symbol) {
        Ok(d) => format!("{d:#}"),
        // A Rust symbol with a suffix a compiler added (`_R…__thunk`).
        Err(_) => match symbol.rfind("__") {
            Some(i) if symbol.starts_with("_R") && i > 2 => {
                match rustc_demangle::try_demangle(&symbol[..i]) {
                    Ok(d) => format!("{d:#}::{}", &symbol[i + 2..]),
                    Err(_) => symbol.to_string(),
                }
            }
            _ => symbol.to_string(),
        },
    }
}

/// The last `::` segments of a demangled path, generics and all, enough to
/// tell functions apart: `<alloc::vec::Vec<i32>>::reserve` → `Vec<i32>::reserve`.
pub fn short_name(symbol: &str) -> String {
    let full = demangle(symbol);
    // Split at `::` outside of brackets.
    let mut parts: Vec<String> = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    let chars: Vec<char> = full.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '<' | '[' | '(' => depth += 1,
            '>' | ']' | ')' => depth -= 1,
            _ => {}
        }
        if depth == 0 && c == ':' && chars.get(i + 1) == Some(&':') {
            parts.push(std::mem::take(&mut current));
            i += 2;
            continue;
        }
        current.push(c);
        i += 1;
    }
    parts.push(current);
    let parts: Vec<String> = parts
        .into_iter()
        .map(|p| {
            // `<alloc::vec::Vec<i32>>` → `Vec<i32>`; `<T as Trait>` stays.
            let p = p.trim();
            if p.starts_with('<') && p.ends_with('>') && !p.contains(" as ") {
                let inner = &p[1..p.len() - 1];
                last_segment(inner).to_string()
            } else {
                p.to_string()
            }
        })
        .collect();
    match parts.len() {
        0 => full,
        1 => parts[0].clone(),
        n => format!("{}::{}", parts[n - 2], parts[n - 1]),
    }
}

/// The last `::` segment of a path, outside brackets.
fn last_segment(path: &str) -> &str {
    let mut depth = 0i32;
    let bytes = path.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'<' | b'[' | b'(' => depth += 1,
            b'>' | b']' | b')' => depth -= 1,
            b':' if depth == 0 && bytes.get(i + 1) == Some(&b':') => {
                start = i + 2;
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    &path[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_read_as_literals() {
        assert_eq!(constant_text("<16: i64>"), "16");
        assert_eq!(constant_text("<1: i1>"), "true");
        assert_eq!(constant_text("builtin.integer <0: i32>"), "0");
    }

    #[test]
    fn gep_indices_read_operands_and_constants() {
        assert_eq!(gep_indices("[OperandIdx(1)]"), [GepIndex::Operand(1)]);
        assert_eq!(
            gep_indices("[0, OperandIdx(2)]"),
            [GepIndex::Const(0), GepIndex::Operand(2)]
        );
    }

    #[test]
    fn types_have_short_forms_and_sizes() {
        assert_eq!(short_type("builtin.integer i32"), "i32");
        assert_eq!(short_type("builtin.integer ui64"), "u64");
        assert_eq!(short_type("llvm.ptr (0)"), "ptr");
        assert_eq!(
            short_type("llvm.array [256 x builtin.integer i32]"),
            "[i32; 256]"
        );
        assert_eq!(
            size_of("llvm.array [256 x builtin.integer i32]"),
            Some(1024)
        );
        assert_eq!(size_of("builtin.integer i1"), Some(1));
    }

    #[test]
    fn rust_symbols_are_demangled() {
        assert_eq!(
            demangle("_RNvCsfSThMsg2AL0_14gemm_tiled_cpu6kernel"),
            "gemm_tiled_cpu::kernel"
        );
        assert_eq!(
            short_name("_RNvCsfSThMsg2AL0_14gemm_tiled_cpu6kernel"),
            "gemm_tiled_cpu::kernel"
        );
        assert_eq!(short_name("memset"), "memset");
    }
}
