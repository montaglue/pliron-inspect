//! Expressions of rebuilt code: what a value computes, folded from the ops
//! that compute it, printed Rust-like with the least parentheses. Integer
//! sums, scalings and shifts are kept as polynomials (`16 * j + k`), so the
//! same index reads the same however a pass spelled it.

use std::collections::BTreeMap;
use std::fmt::Write;

use super::sem::{BinOp, CmpOp};

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// A variable.
    Name(String),
    /// A literal as written.
    Lit(String),
    Int(i64),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Cmp(CmpOp, Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    /// What a pointer points to: `*p`.
    Deref(Box<Expr>),
    /// The address of something: `&a[i]`.
    Ref(Box<Expr>),
    Index(Box<Expr>, Box<Expr>),
    /// A pointer advanced by a byte offset that is no whole element.
    Offset(Box<Expr>, Box<Expr>),
    Field(Box<Expr>, String),
    Call(String, Vec<Expr>),
    Select(Box<Expr>, Box<Expr>, Box<Expr>),
    /// An aggregate built element by element from `base` (`None`:
    /// undefined): the elements set, by index path, in order.
    Aggregate(Option<Box<Expr>>, Vec<(Vec<u64>, Expr)>),
    Undef,
}

impl Expr {
    pub fn bin(op: BinOp, a: Expr, b: Expr) -> Expr {
        Expr::Bin(op, Box::new(a), Box::new(b))
    }

    pub fn cmp(op: CmpOp, a: Expr, b: Expr) -> Expr {
        Expr::Cmp(op, Box::new(a), Box::new(b))
    }

    /// The literal as an integer, if it is one.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Expr::Int(v) => Some(*v),
            Expr::Lit(text) => parse_int(text),
            _ => None,
        }
    }

    /// The negation, pushed into comparisons: `!(a < b)` → `a >= b`.
    pub fn negate(self) -> Expr {
        match self {
            Expr::Cmp(op, a, b) => Expr::Cmp(op.negate(), a, b),
            Expr::Not(inner) => *inner,
            Expr::And(a, b) => Expr::Or(Box::new(a.negate()), Box::new(b.negate())),
            Expr::Or(a, b) => Expr::And(Box::new(a.negate()), Box::new(b.negate())),
            Expr::Lit(text) if text == "true" => Expr::Lit("false".into()),
            Expr::Lit(text) if text == "false" => Expr::Lit("true".into()),
            other => Expr::Not(Box::new(other)),
        }
    }

    /// The expression simplified: integer arithmetic in normal form
    /// (products of variables kept whole unless `expand`), `x ^ true` as
    /// `!x`, constants folded.
    pub fn simplify(self, expand: bool) -> Expr {
        match self {
            Expr::Bin(op, a, b) => {
                let a = a.simplify(expand);
                let b = b.simplify(expand);
                match op {
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Shl => {
                        let e = Expr::Bin(op, Box::new(a), Box::new(b));
                        match Poly::of(&e, expand) {
                            Some(p) => p.to_expr(),
                            None => e,
                        }
                    }
                    BinOp::Xor
                        if b.as_int() == Some(-1) || matches!(&b, Expr::Lit(t) if t == "true") =>
                    {
                        a.negate()
                    }
                    _ => Expr::Bin(op, Box::new(a), Box::new(b)),
                }
            }
            Expr::Cmp(op, a, b) => {
                let a = a.simplify(expand);
                let b = b.simplify(expand);
                // Constants on the right.
                if a.as_int().is_some() && b.as_int().is_none() {
                    Expr::Cmp(op.swap(), Box::new(b), Box::new(a))
                } else {
                    Expr::Cmp(op, Box::new(a), Box::new(b))
                }
            }
            Expr::Not(a) => a.simplify(expand).negate(),
            Expr::And(a, b) => {
                Expr::And(Box::new(a.simplify(expand)), Box::new(b.simplify(expand)))
            }
            Expr::Or(a, b) => Expr::Or(Box::new(a.simplify(expand)), Box::new(b.simplify(expand))),
            Expr::Deref(a) => Expr::Deref(Box::new(a.simplify(expand))),
            Expr::Ref(a) => Expr::Ref(Box::new(a.simplify(expand))),
            Expr::Index(a, b) => {
                Expr::Index(Box::new(a.simplify(expand)), Box::new(b.simplify(expand)))
            }
            Expr::Offset(a, b) => {
                Expr::Offset(Box::new(a.simplify(expand)), Box::new(b.simplify(expand)))
            }
            Expr::Field(a, f) => Expr::Field(Box::new(a.simplify(expand)), f),
            Expr::Call(f, args) => {
                Expr::Call(f, args.into_iter().map(|a| a.simplify(expand)).collect())
            }
            Expr::Select(c, a, b) => Expr::Select(
                Box::new(c.simplify(expand)),
                Box::new(a.simplify(expand)),
                Box::new(b.simplify(expand)),
            ),
            Expr::Aggregate(base, elems) => Expr::Aggregate(
                base.map(|b| Box::new(b.simplify(expand))),
                elems
                    .into_iter()
                    .map(|(path, e)| (path, e.simplify(expand)))
                    .collect(),
            ),
            other => other,
        }
    }

    /// `self`, a byte offset, as a count of `size`-byte elements, if it is
    /// a whole number of them.
    pub fn divided_by(&self, size: u64) -> Option<Expr> {
        if size == 0 {
            return None;
        }
        if size == 1 {
            return Some(self.clone());
        }
        let poly = Poly::of(self, false).unwrap_or_else(|| Poly::atom(self.clone()));
        poly.divided_by(size as i64).map(|p| p.to_expr())
    }

    pub fn print(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, 0);
        out
    }

    fn write(&self, out: &mut String, min: u8) {
        let prec = self.precedence();
        let paren = prec < min;
        if paren {
            out.push('(');
        }
        match self {
            Expr::Name(name) => out.push_str(name),
            Expr::Lit(text) => out.push_str(text),
            Expr::Int(v) => write_int(out, *v),
            Expr::Undef => out.push_str("undef"),
            Expr::Bin(BinOp::MulHigh, a, b) => {
                out.push_str("mulhi(");
                a.write(out, 0);
                out.push_str(", ");
                b.write(out, 0);
                out.push(')');
            }
            Expr::Bin(op, a, b) => {
                // Left-associative: the right operand binds tighter, but for
                // a product of products.
                a.write(out, prec);
                let _ = write!(out, " {} ", op.symbol());
                let associative = *op == BinOp::Mul && matches!(**b, Expr::Bin(BinOp::Mul, ..));
                b.write(out, if associative { prec } else { prec + 1 });
            }
            Expr::Cmp(op, a, b) => {
                a.write(out, prec + 1);
                let _ = write!(out, " {} ", op.symbol());
                b.write(out, prec + 1);
            }
            Expr::Not(a) => {
                out.push('!');
                a.write(out, prec);
            }
            Expr::And(a, b) => {
                a.write(out, prec);
                out.push_str(" && ");
                b.write(out, prec + 1);
            }
            Expr::Or(a, b) => {
                a.write(out, prec);
                out.push_str(" || ");
                b.write(out, prec + 1);
            }
            Expr::Deref(a) => {
                out.push('*');
                a.write(out, prec);
            }
            // An address computed by offsetting is a pointer already.
            Expr::Ref(a) if matches!(**a, Expr::Offset(..)) => a.write(out, min),
            Expr::Ref(a) => {
                out.push('&');
                a.write(out, prec);
            }
            Expr::Index(a, i) => {
                a.write(out, prec);
                out.push('[');
                i.write(out, 0);
                out.push(']');
            }
            Expr::Offset(a, off) => {
                a.write(out, 15);
                out.push_str(".byte_add(");
                off.write(out, 0);
                out.push(')');
            }
            Expr::Field(a, field) => {
                a.write(out, prec);
                out.push('.');
                out.push_str(field);
            }
            Expr::Call(f, args) => {
                out.push_str(f);
                out.push('(');
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    arg.write(out, 0);
                }
                out.push(')');
            }
            Expr::Select(c, a, b) => {
                out.push_str("if ");
                c.write(out, 1);
                out.push_str(" { ");
                a.write(out, 0);
                out.push_str(" } else { ");
                b.write(out, 0);
                out.push_str(" }");
            }
            Expr::Aggregate(base, elems) => write_aggregate(out, base.as_deref(), elems),
        }
        if paren {
            out.push(')');
        }
    }

    /// Rust's precedence levels, loosest first.
    fn precedence(&self) -> u8 {
        match self {
            Expr::Select(..) => 1,
            Expr::Or(..) => 5,
            Expr::And(..) => 6,
            Expr::Cmp(..) => 7,
            Expr::Bin(op, ..) => match op {
                BinOp::Or => 8,
                BinOp::Xor => 9,
                BinOp::And => 10,
                BinOp::Shl | BinOp::Shr => 11,
                BinOp::Add | BinOp::Sub => 12,
                BinOp::Mul | BinOp::Div | BinOp::Rem => 13,
                BinOp::MulHigh => 16,
            },
            Expr::Int(v) if *v < 0 => 14,
            Expr::Ref(a) if matches!(**a, Expr::Offset(..)) => 15,
            Expr::Not(_) | Expr::Deref(_) | Expr::Ref(_) => 14,
            Expr::Index(..) | Expr::Field(..) | Expr::Call(..) | Expr::Offset(..) => 15,
            _ => 16,
        }
    }
}

fn write_int(out: &mut String, v: i64) {
    // Masks and large powers of two read better in hex.
    let u = v as u64;
    if v > 4096 && ((u & (u + 1)) == 0 || u.is_power_of_two()) {
        let _ = write!(out, "{u:#x}");
    } else {
        let _ = write!(out, "{v}");
    }
}

fn write_aggregate(out: &mut String, base: Option<&Expr>, elems: &[(Vec<u64>, Expr)]) {
    // A flat array set element by element from nothing: `[v; n]` when all
    // are the same, else the elements.
    let flat: Option<Vec<(u64, &Expr)>> = elems
        .iter()
        .map(|(path, e)| (path.len() == 1).then(|| (path[0], e)))
        .collect();
    if base.is_none()
        && let Some(mut flat) = flat
    {
        flat.sort_by_key(|(i, _)| *i);
        flat.dedup_by_key(|(i, _)| *i);
        let complete = flat.iter().enumerate().all(|(k, (i, _))| *i == k as u64);
        if complete && !flat.is_empty() {
            let first = flat[0].1.print();
            if flat.len() > 1 && flat.iter().all(|(_, e)| e.print() == first) {
                let _ = write!(out, "[{first}; {}]", flat.len());
                return;
            }
            if flat.len() <= 8 {
                out.push('[');
                for (k, (_, e)) in flat.iter().enumerate() {
                    if k > 0 {
                        out.push_str(", ");
                    }
                    e.write(out, 0);
                }
                out.push(']');
                return;
            }
        }
    }
    match base {
        Some(base) => base.write(out, 15),
        None => out.push_str("undef"),
    }
    out.push_str(" with {");
    for (k, (path, e)) in elems.iter().enumerate() {
        if k > 0 {
            out.push(',');
        }
        if k == 6 && elems.len() > 8 {
            let _ = write!(out, " …{} more", elems.len() - 6);
            break;
        }
        out.push(' ');
        for i in path {
            let _ = write!(out, "[{i}]");
        }
        out.push_str(" = ");
        e.write(out, 0);
    }
    out.push_str(" }");
}

pub fn parse_int(text: &str) -> Option<i64> {
    let t = text.trim();
    if let Some(hex) = t.strip_prefix("0x") {
        return u64::from_str_radix(hex, 16).ok().map(|v| v as i64);
    }
    t.parse().ok()
}

/// An integer polynomial over atoms (sub-expressions it does not look
/// into): monomials by their atoms' printed forms, with coefficients.
#[derive(Clone, Debug, Default)]
struct Poly {
    terms: BTreeMap<Vec<String>, (i64, Vec<Expr>)>,
}

/// A monomial: its atoms' printed forms, and its coefficient with the atoms.
type Term<'a> = (&'a Vec<String>, &'a (i64, Vec<Expr>));

/// Products of more terms than this stay unexpanded.
const MAX_TERMS: usize = 16;

impl Poly {
    fn constant(c: i64) -> Poly {
        let mut p = Poly::default();
        if c != 0 {
            p.terms.insert(Vec::new(), (c, Vec::new()));
        }
        p
    }

    fn atom(e: Expr) -> Poly {
        let mut p = Poly::default();
        p.terms.insert(vec![e.print()], (1, vec![e]));
        p
    }

    /// `e` as a polynomial, if its root is arithmetic.
    fn of(e: &Expr, expand: bool) -> Option<Poly> {
        match e {
            Expr::Bin(BinOp::Add, a, b) => {
                Some(Self::of_or_atom(a, expand).add(&Self::of_or_atom(b, expand), 1))
            }
            Expr::Bin(BinOp::Sub, a, b) => {
                Some(Self::of_or_atom(a, expand).add(&Self::of_or_atom(b, expand), -1))
            }
            Expr::Bin(BinOp::Shl, a, b) => {
                let k = b.as_int().filter(|k| (0..48).contains(k))?;
                Some(Self::of_or_atom(a, expand).scale(1 << k))
            }
            Expr::Bin(BinOp::Mul, a, b) => {
                if let Some(c) = b.as_int() {
                    return Some(Self::of_or_atom(a, expand).scale(c));
                }
                if let Some(c) = a.as_int() {
                    return Some(Self::of_or_atom(b, expand).scale(c));
                }
                if !expand {
                    return None;
                }
                let pa = Self::of_or_atom(a, expand);
                let pb = Self::of_or_atom(b, expand);
                (pa.terms.len() * pb.terms.len() <= MAX_TERMS).then(|| pa.mul(&pb))
            }
            _ => e.as_int().map(Poly::constant),
        }
    }

    fn of_or_atom(e: &Expr, expand: bool) -> Poly {
        Self::of(e, expand).unwrap_or_else(|| Poly::atom(e.clone()))
    }

    fn add(mut self, other: &Poly, sign: i64) -> Poly {
        for (key, (c, atoms)) in &other.terms {
            let entry = self.terms.entry(key.clone()).or_insert((0, atoms.clone()));
            entry.0 = entry.0.wrapping_add(c.wrapping_mul(sign));
        }
        self.terms.retain(|_, (c, _)| *c != 0);
        self
    }

    fn scale(mut self, k: i64) -> Poly {
        for (c, _) in self.terms.values_mut() {
            *c = c.wrapping_mul(k);
        }
        self.terms.retain(|_, (c, _)| *c != 0);
        self
    }

    fn mul(&self, other: &Poly) -> Poly {
        let mut out = Poly::default();
        for (ka, (ca, aa)) in &self.terms {
            for (kb, (cb, ab)) in &other.terms {
                let mut atoms: Vec<(String, Expr)> = ka
                    .iter()
                    .cloned()
                    .zip(aa.iter().cloned())
                    .chain(kb.iter().cloned().zip(ab.iter().cloned()))
                    .collect();
                atoms.sort_by(|x, y| x.0.cmp(&y.0));
                let key: Vec<String> = atoms.iter().map(|(k, _)| k.clone()).collect();
                let exprs: Vec<Expr> = atoms.into_iter().map(|(_, e)| e).collect();
                let mut term = Poly::default();
                term.terms.insert(key, (ca.wrapping_mul(*cb), exprs));
                out = out.add(&term, 1);
            }
        }
        out
    }

    fn divided_by(&self, k: i64) -> Option<Poly> {
        let mut out = self.clone();
        for (c, _) in out.terms.values_mut() {
            if *c % k != 0 {
                return None;
            }
            *c /= k;
        }
        Some(out)
    }

    /// The polynomial as an expression: higher degrees first, then by name,
    /// the constant last; subtraction for negative coefficients.
    fn to_expr(&self) -> Expr {
        let mut terms: Vec<Term> = self.terms.iter().collect();
        terms.sort_by(|(ka, _), (kb, _)| {
            let constant = |k: &Vec<String>| k.is_empty();
            constant(ka)
                .cmp(&constant(kb))
                .then(kb.len().cmp(&ka.len()))
                .then(ka.cmp(kb))
        });
        // A positive term first, where there is one.
        if let Some(pos) = terms.iter().position(|(_, (c, _))| *c > 0) {
            let first = terms.remove(pos);
            terms.insert(0, first);
        }
        let mut out: Option<Expr> = None;
        for (_, (c, atoms)) in terms {
            let magnitude = c.unsigned_abs() as i64;
            let monomial = |m: i64| -> Expr {
                let mut product: Option<Expr> = None;
                for a in atoms {
                    product = Some(match product {
                        None => a.clone(),
                        Some(p) => Expr::bin(BinOp::Mul, p, a.clone()),
                    });
                }
                match product {
                    None => Expr::Int(m),
                    Some(p) if m == 1 => p,
                    Some(p) => Expr::bin(BinOp::Mul, Expr::Int(m), p),
                }
            };
            out = Some(match out {
                None if *c < 0 => {
                    let m = monomial(magnitude);
                    match m {
                        Expr::Int(v) => Expr::Int(-v),
                        other => Expr::bin(BinOp::Mul, Expr::Int(-1), other),
                    }
                }
                None => monomial(magnitude),
                Some(acc) if *c < 0 => Expr::bin(BinOp::Sub, acc, monomial(magnitude)),
                Some(acc) => Expr::bin(BinOp::Add, acc, monomial(magnitude)),
            });
        }
        out.unwrap_or(Expr::Int(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(name: &str) -> Expr {
        Expr::Name(name.into())
    }

    #[test]
    fn index_arithmetic_reads_as_a_polynomial() {
        // ((j << 4) + k) << 2
        let e = Expr::bin(
            BinOp::Shl,
            Expr::bin(
                BinOp::Add,
                Expr::bin(BinOp::Shl, n("j"), Expr::Int(4)),
                n("k"),
            ),
            Expr::Int(2),
        );
        assert_eq!(e.clone().simplify(false).print(), "64 * j + 4 * k");
        assert_eq!(e.divided_by(4).unwrap().print(), "16 * j + k");
    }

    #[test]
    fn products_of_variables_stay_whole_unless_expanded() {
        // (i * n + k) * 4 with i*n kept as an atom.
        let e = Expr::bin(
            BinOp::Mul,
            Expr::bin(BinOp::Add, Expr::bin(BinOp::Mul, n("i"), n("n")), n("k")),
            Expr::Int(4),
        );
        assert_eq!(e.clone().simplify(false).print(), "4 * i * n + 4 * k");
        assert_eq!(e.divided_by(4).unwrap().print(), "i * n + k");
        let expanded = Expr::bin(
            BinOp::Mul,
            Expr::bin(
                BinOp::Add,
                Expr::bin(BinOp::Mul, Expr::Int(16), n("i")),
                n("l"),
            ),
            n("n"),
        );
        assert_eq!(expanded.simplify(true).print(), "16 * i * n + l * n");
    }

    #[test]
    fn subtraction_and_constants() {
        let e = Expr::bin(
            BinOp::Sub,
            Expr::bin(BinOp::Add, n("a"), Expr::Int(3)),
            n("b"),
        );
        assert_eq!(e.simplify(false).print(), "a - b + 3");
        let e = Expr::bin(BinOp::Sub, Expr::Int(0), n("a"));
        assert_eq!(e.simplify(false).print(), "-1 * a");
    }

    #[test]
    fn parentheses_only_where_needed() {
        let e = Expr::bin(
            BinOp::Mul,
            Expr::bin(BinOp::Add, n("a"), n("b")),
            Expr::bin(BinOp::Shr, n("c"), Expr::Int(2)),
        );
        assert_eq!(e.print(), "(a + b) * (c >> 2)");
        let c = Expr::And(
            Box::new(Expr::cmp(CmpOp::Lt, n("i"), n("n"))),
            Box::new(Expr::cmp(CmpOp::Lt, n("j"), n("n"))),
        );
        assert_eq!(c.clone().print(), "i < n && j < n");
        assert_eq!(c.negate().print(), "i >= n || j >= n");
    }

    #[test]
    fn arrays_built_element_by_element() {
        let zeros = Expr::Aggregate(None, (0..256).map(|i| (vec![i], Expr::Int(0))).collect());
        assert_eq!(zeros.print(), "[0; 256]");
        let pair = Expr::Aggregate(None, vec![(vec![0], n("p")), (vec![1], n("len"))]);
        assert_eq!(pair.print(), "[p, len]");
    }
}
