//! Port of Crabbit's pliron-bpgo alignment, LLVM and AArch64 backward
//! passes to immutable snapshots. No dialect registration or mutable Context.
//! Keep the matching rule and its targets alongside each derived estimate.
use super::*;
use ir::{Function, Functions, Metrics, Op};
use pliron_db::Snapshot;
use std::collections::{HashSet, VecDeque};

pub(super) fn analyze(
    lib: &Library,
    build: &Build,
    db: &Connection,
    map: Option<&CodeMap>,
    run: &mut Run,
) -> Result<()> {
    let last = build.host_last();
    let label = |n: usize| map.map_or(build.steps[n].label.as_str(), |m| m.steps[n].as_str());
    let names: HashSet<String> = db
        .prepare("SELECT DISTINCT symbol FROM site")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if names.is_empty() {
        return Ok(());
    }
    let mut output = ir::read(&lib.snapshot(build, last)?, &names)?;
    for (name, f) in &mut output {
        attach(
            db,
            name,
            f,
            map,
            build.artifact.as_deref(),
            label(last),
            run,
        )?;
    }
    output.retain(|_, f| f.ops.iter().any(|o| !o.cost.is_empty()));
    for n in (0..=last).rev() {
        if output.is_empty() {
            break;
        }
        save(db, n, &output)?;
        run.steps.push(n);
        if n == 0 {
            break;
        }
        let pass = label(n);
        let previous = lib.snapshot(build, n - 1)?;
        let mut input = ir::read(&previous, &output.keys().cloned().collect())?;
        let linkage = (pass == "apply-module-linkage")
            .then(|| lib.snapshot(build, n))
            .transpose()?;
        for (symbol, after) in output {
            if let Some(before) = input.get_mut(&symbol) {
                let bodies = linkage.as_ref().map(|current| (&previous, current));
                if !transfer(db, n, pass, before, &after, bodies)? {
                    input.remove(&symbol);
                    run.stops
                        .insert(symbol, format!("step {n}: no backward rule for {pass}"));
                }
            } else {
                run.stops
                    .insert(symbol, format!("step {n}: function absent before {pass}"));
            }
        }
        output = input;
    }
    Ok(())
}

fn save(db: &Connection, step: usize, funcs: &Functions) -> Result<()> {
    let mut insert = db.prepare_cached("INSERT INTO cost VALUES(?,?,?,?,?)")?;
    for f in funcs.values() {
        for op in &f.ops {
            for (key, v) in &op.cost {
                insert.execute(params![step, op.line, op.col, key, v])?;
            }
        }
    }
    Ok(())
}

fn attach(
    db: &Connection,
    name: &str,
    f: &mut Function,
    map: Option<&CodeMap>,
    artifact: Option<&pliron_db::artifact::Artifact>,
    label: &str,
    run: &mut Run,
) -> Result<()> {
    let mut layout = BTreeMap::new();
    let mut instructions = vec![0u64; f.blocks.len()];
    if let Some(map) = map {
        for r in map.ranges.iter().filter(|r| r.symbol == name) {
            let mut candidates = f
                .ops
                .iter()
                .enumerate()
                .skip(1)
                .filter(|(_, o)| o.line == r.line && r.column.is_none_or(|c| o.col == c));
            let (i, _) = candidates
                .next()
                .context("code range refers to a missing operation")?;
            ensure!(
                candidates.next().is_none(),
                "ambiguous operation for byte range"
            );
            ensure!(
                r.start < r.end && layout.insert(r.start, (r.end, i)).is_none(),
                "invalid code range"
            );
            let block = f
                .blocks
                .iter()
                .position(|(_, ops)| ops.contains(&i))
                .context("missing block")?;
            instructions[block] += u64::from(r.instructions.unwrap_or(1));
        }
        let mut previous = 0;
        for (&start, &(end, _)) in &layout {
            ensure!(start >= previous, "overlapping byte ranges");
            previous = end;
        }
    } else if let Some(artifact) = artifact {
        // Resolve embedded ranges by node ID in linear time, even when
        // several printed operations share the same line.
        let mut nodes = HashMap::new();
        for (block, (_, ops)) in f.blocks.iter().enumerate() {
            for i in ops.clone() {
                if let Some(id) = f.ops[i].node {
                    nodes.insert(id, (i, block));
                }
            }
        }
        let mut end = 0;
        for r in artifact.ranges(name)? {
            let &(i, block) = nodes
                .get(&r.op)
                .context("machine range outside indexed function")?;
            let op = &f.ops[i];
            ensure!(
                op.line == r.line && op.col == r.column && r.start >= end && r.end > r.start,
                "invalid machine range for {name}"
            );
            layout.insert(r.start, (r.end, i));
            instructions[block] += u64::from(r.instructions);
            end = r.end;
        }
    } else if label == "aarch64-encode" {
        let mut offset = 0;
        for (bi, (_, ops)) in f.blocks.iter().enumerate() {
            let next = f.blocks.get(bi + 1).map(|(s, _)| s.as_str());
            for i in ops.clone() {
                let len = f.ops[i].bytes(next)?;
                if len > 0 {
                    layout.insert(offset, (offset + len, i));
                }
                instructions[bi] += len / 4;
                offset += len;
            }
        }
    }
    let mut sites = db.prepare("SELECT id,offset FROM site WHERE symbol=?")?;
    let mut events =
        db.prepare_cached("SELECT kind,sum(value),count(*) FROM event WHERE site=? GROUP BY kind")?;
    let mut rows = sites.query([name])?;
    while let Some(row) = rows.next()? {
        let site: i64 = row.get(0)?;
        let offset: Option<u64> = row.get(1)?;
        let i = match offset {
            None => 0, // A symbol alone supports only function-level attribution.
            Some(off) => match layout.range(..=off).next_back() {
                Some((_, &(end, i))) if off < end => i,
                _ => {
                    *run.diagnostics
                        .entry("unresolved_code_sites".into())
                        .or_default() += 1;
                    continue;
                }
            },
        };
        let op = &mut f.ops[i];
        db.execute(
            "UPDATE site SET line=?,col=? WHERE id=?",
            params![op.line, op.col, site],
        )?;
        let mut totals = events.query([site])?;
        while let Some(row) = totals.next()? {
            let k: String = row.get(0)?;
            *op.cost.entry(k.clone()).or_default() += row.get::<_, f64>(1)?;
            if k == "allocated.bytes" {
                *op.cost.entry("allocations".into()).or_default() += row.get::<_, f64>(2)?;
            }
        }
        if matches!(run.collector, Collector::Heaptrack) {
            let peak:f64=db.query_row("SELECT coalesce(sum(CASE kind WHEN 'allocated.bytes' THEN value ELSE -value END),0)
                FROM event WHERE site=? AND rowid<=(SELECT CAST(value AS INTEGER) FROM metadata WHERE key='peak.row')",[site],|r|r.get(0))?;
            *op.cost.entry("peak.live.bytes".into()).or_default() += peak;
        }
    }
    for ((_, range), n) in f.blocks.iter().zip(instructions) {
        if n == 0 {
            continue;
        }
        let total: f64 = f.ops[range.clone()]
            .iter()
            .filter_map(|o| o.cost.get("instructions"))
            .sum();
        if total > 0. {
            for op in &mut f.ops[range.clone()] {
                op.cost.insert("executions".into(), total / n as f64);
            }
        }
    }
    Ok(())
}

struct Alignment {
    pairs: Vec<Option<usize>>,
    kept: Vec<bool>,
    replaced: HashMap<usize, std::rc::Rc<[usize]>>,
}

fn align(a: &Function, b: &Function, machine: bool) -> Alignment {
    let keys = |f: &Function| {
        f.ops
            .iter()
            .map(|op| {
                if machine {
                    format!("{}|{:?}", op.name, op.derived)
                } else if let Some(id) = op.id {
                    format!("{}|#{id}/{:?}", op.name, op.call)
                } else {
                    format!("{}|{:?}", op.name, op.sources())
                }
            })
            .collect::<Vec<_>>()
    };
    let (ak, bk) = (keys(a), keys(b));
    let mut pairs = vec![None; b.ops.len()];
    let mut kept = vec![false; a.ops.len()];
    let mut gaps = vec![];
    let blocks: HashMap<_, _> = a.blocks.iter().map(|(l, r)| (l, r)).collect();
    for (label, br) in &b.blocks {
        let Some(ar) = blocks.get(label).copied() else {
            continue;
        };
        let mut start = (ar.start, br.start);
        for (i, j) in matching(&ak[ar.clone()], &bk[br.clone()])
            .into_iter()
            .chain([(ar.len(), br.len())])
        {
            let (i, j) = (ar.start + i, br.start + j);
            if i > start.0 && j > start.1 {
                gaps.push((start.0..i, start.1..j));
            }
            if i < ar.end {
                pairs[j] = Some(i);
                kept[i] = true;
            }
            start = (i + 1, j + 1);
        }
    }
    let mut left = HashMap::<_, VecDeque<_>>::new();
    for i in 1..a.ops.len() {
        if !kept[i] {
            left.entry(&ak[i]).or_default().push_back(i);
        }
    }
    for j in 1..b.ops.len() {
        if pairs[j].is_none()
            && let Some(i) = left.get_mut(&bk[j]).and_then(VecDeque::pop_front)
        {
            pairs[j] = Some(i);
            kept[i] = true;
        }
    }
    let mut replaced = HashMap::new();
    for (ins, outs) in gaps {
        let deleted: std::rc::Rc<[usize]> = ins.filter(|&i| !kept[i]).collect();
        for j in outs.filter(|&j| pairs[j].is_none()) {
            replaced.insert(j, deleted.clone());
        }
    }
    Alignment {
        pairs,
        kept,
        replaced,
    }
}

fn root(id: i64) -> &'static str {
    match id {
        -1 => "abi",
        -2 => "regalloc",
        -3 => "frame",
        -6 => "midend",
        _ => "unattributed",
    }
}
struct Targets(&'static str, Vec<usize>);

fn targets(a: &[Op], o: &Op, j: usize, pass: &str, m: &Alignment) -> Targets {
    let machine = pass.starts_with("aarch64-");
    let intersects = |i: usize, set: &[i64]| a[i].sources().iter().any(|d| set.contains(d));
    if let Some(i) = m.pairs[j] {
        let mut to = vec![i];
        if !machine && !o.many.is_empty() && o.many != a[i].many {
            to.extend(
                (1..a.len())
                    .filter(|&d| !m.kept[d] && a[d].name == o.name && intersects(d, &o.many)),
            );
        }
        return Targets(if to.len() == 1 { "aligned" } else { "merged" }, to);
    }
    if machine && let Some(d) = o.derived.filter(|d| *d < 0) {
        return Targets(root(d), vec![0]);
    }
    if pass == "llvm-unroll" && !o.sources().is_empty() {
        let originals: Vec<_> = (1..a.len())
            .filter(|&i| m.kept[i] && a[i].name == o.name && a[i].sources() == o.sources())
            .collect();
        if !originals.is_empty() {
            return Targets("clone", originals);
        }
    }
    if let Some(replaced) = m.replaced.get(&j) {
        let to: Vec<_> = replaced
            .iter()
            .copied()
            .filter(|&i| {
                if machine {
                    o.derived.is_none() || a[i].derived.is_none() || a[i].derived == o.derived
                } else {
                    o.sources().is_empty() || intersects(i, o.sources())
                }
            })
            .collect();
        if !to.is_empty() {
            return Targets("replacement", to);
        }
    }
    if machine {
        if let Some(d) = o.derived {
            let to: Vec<_> = (1..a.len())
                .filter(|&i| m.kept[i] && a[i].derived == Some(d))
                .collect();
            if !to.is_empty() {
                return Targets(
                    if pass == "aarch64-register-allocate" {
                        "regalloc"
                    } else {
                        "derived"
                    },
                    to,
                );
            }
        }
    } else {
        for (kept, same) in [(false, true), (false, false), (true, true), (true, false)] {
            let to: Vec<_> = (1..a.len())
                .filter(|&i| {
                    m.kept[i] == kept
                        && (!same || a[i].name == o.name)
                        && intersects(i, o.sources())
                })
                .collect();
            if !to.is_empty() {
                return Targets("sources", to);
            }
        }
    }
    Targets("unattributed", vec![0])
}

fn apply(input: &mut Metrics, output: &Metrics, rule: &str, share: f64) {
    for (metric, &value) in output {
        let decision = matches!(
            rule,
            "regalloc" | "abi" | "frame" | "midend" | "unattributed"
        );
        if metric == "executions" && decision {
            continue;
        }
        let key = if decision && metric == "cycles" {
            format!("{rule}.cycles")
        } else {
            metric.clone()
        };
        let n = input.entry(key).or_default();
        if metric == "executions" && rule != "clone" {
            *n = n.max(value);
        } else {
            *n += value * share;
        }
    }
}

// Crabbit copies module linkage and visibility to the llvm.func header.
// Check block layout and the printed instruction range before treating this
// as positional identity. Equal opcodes alone would miss operand edits.
fn same_linkage_body(a: &Function, b: &Function, old: &Snapshot, new: &Snapshot) -> Result<bool> {
    if a.ops[0].name != "llvm.func" || a.blocks != b.blocks || a.ops.len() < 2 {
        return Ok(false);
    }
    let first = a.ops[1].line;
    let next = b.ops[1].line;
    for (x, y) in a.ops.iter().zip(&b.ops).skip(1) {
        if x.line < first || y.line < next || x.line - first != y.line - next || x.col != y.col {
            return Ok(false);
        }
    }
    for (left, right) in (first..=a.ops.last().unwrap().line).zip(next..=b.ops.last().unwrap().line)
    {
        if old.line(left)? != new.line(right)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn transfer(
    db: &Connection,
    step: usize,
    pass: &str,
    a: &mut Function,
    b: &Function,
    linkage: Option<(&Snapshot, &Snapshot)>,
) -> Result<bool> {
    let same =
        a.ops.len() == b.ops.len() && a.ops.iter().zip(&b.ops).all(|(x, y)| x.name == y.name);
    let metadata_only = if let Some((old, new)) = linkage {
        same && same_linkage_body(a, b, old, new)?
    } else {
        false
    };
    let identity = same
        && (metadata_only
            || matches!(pass, "llvm-op-ids" | "aarch64-op-ids")
            || (a.digest.clone().finalize() == b.digest.clone().finalize()
                && a.digest.clone().finalize() != Sha256::digest([])));
    let isel = pass == "llvm-to-aarch64-isel";
    let alignment = if identity || isel {
        None
    } else if supported(pass) {
        Some(align(a, b, pass.starts_with("aarch64-")))
    } else {
        return Ok(false);
    };
    let mut by_id = HashMap::<i64, Vec<usize>>::new();
    if isel {
        for (i, op) in a.ops.iter().enumerate().skip(1) {
            if let Some(id) = op.id {
                by_id.entry(id).or_default().push(i);
            }
        }
    }
    let mut insert = db.prepare_cached("INSERT INTO origin VALUES(?,?,?,?,?,?,?)")?;
    let mut clones = vec![];
    for (j, o) in b.ops.iter().enumerate() {
        if o.cost.is_empty() {
            continue;
        }
        let Targets(rule, to) = if metadata_only {
            Targets("linkage", vec![j])
        } else if j == 0 || identity {
            Targets("identity", vec![j])
        } else if let Some(m) = &alignment {
            targets(&a.ops, o, j, pass, m)
        } else {
            match o.derived {
                Some(d) if d < 0 => Targets(root(d), vec![0]),
                Some(d) if by_id.contains_key(&d) => Targets("isel", by_id[&d].clone()),
                _ => Targets("unattributed", vec![0]),
            }
        };
        let share = 1. / to.len() as f64;
        for i in to {
            let parent = &mut a.ops[i];
            insert.execute(params![
                step,
                o.line,
                o.col,
                parent.line,
                parent.col,
                rule,
                share
            ])?;
            if rule == "clone" {
                clones.push((i, j, share));
            } else {
                apply(&mut parent.cost, &o.cost, rule, share);
            }
        }
    }
    for (i, j, share) in clones {
        apply(&mut a.ops[i].cost, &b.ops[j].cost, "clone", share);
    }
    a.level_executions();
    Ok(true)
}

fn supported(pass: &str) -> bool {
    matches!(
        pass,
        "aarch64-asm-lower"
            | "aarch64-block-placement"
            | "aarch64-blockmap-ids"
            | "aarch64-branch-relax"
            | "aarch64-encode"
            | "aarch64-frame-lower"
            | "aarch64-legalize"
            | "aarch64-machine-cfg-cleanup"
            | "aarch64-post-ra-opts"
            | "aarch64-register-allocate"
            | "aarch64-target-opts-pre-ra"
            | "llvm-aarch64-linux-abi"
            | "llvm-adce"
            | "llvm-div-strength-reduce"
            | "llvm-global-dse"
            | "llvm-gvn"
            | "llvm-if-convert"
            | "llvm-inline"
            | "llvm-jump-threading"
            | "llvm-legalize-vectors"
            | "llvm-licm"
            | "llvm-loop-carried-fwd"
            | "llvm-pin-type-punned-slots"
            | "llvm-simplify"
            | "llvm-simplify-cfg"
            | "llvm-sink"
            | "llvm-sroa"
            | "llvm-unroll"
            | "llvm-vectorize"
            | "mem2reg"
            | "verify-llvm-for-aarch64-linux"
    )
}
// Adapted from pliron-bpgo/src/align.rs (Apache-2.0).
const LCS_LIMIT: usize = 4_000_000;
fn matching(a: &[String], b: &[String]) -> Vec<(usize, usize)> {
    if a.len().saturating_mul(b.len()) > LCS_LIMIT {
        let mut pairs = Vec::new();
        let mut j = 0;
        for (i, key) in a.iter().enumerate() {
            if let Some(off) = b[j..].iter().position(|k| k == key) {
                pairs.push((i, j + off));
                j += off + 1;
            }
        }
        return pairs;
    }
    let (n, m) = (a.len(), b.len());
    let mut dp = vec![0u32; (n + 1) * (m + 1)];
    let at = |i: usize, j: usize| i * (m + 1) + j;
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[at(i, j)] = if a[i] == b[j] {
                dp[at(i + 1, j + 1)] + 1
            } else {
                dp[at(i + 1, j)].max(dp[at(i, j + 1)])
            };
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if dp[at(i + 1, j)] >= dp[at(i, j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::matching;

    fn keys(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn lcs_keeps_order_and_skips_insertions() {
        let pairs = matching(&keys("a b c d"), &keys("a x b c y d"));
        assert_eq!(pairs, vec![(0, 0), (1, 2), (2, 3), (3, 5)]);
    }
}
