//! A program's structure, for the views that show it above the level of
//! single ops: its functions, their control flow (dominators,
//! post-dominators, natural loops), what their ops mean, and their code
//! rebuilt as structured statements and folded expressions.

use std::collections::HashMap;

use pliron_lsp_protocol::op_traits;

use super::Ir;

pub mod changes;
pub mod code;
pub mod expr;
pub mod sem;
pub mod structure;
pub mod views;

/// A function of the IR: a symbol op, other than a symbol table (a module),
/// whose first region has blocks.
#[derive(Clone, Debug)]
pub struct Function {
    pub op: u32,
    pub body: u32,
    pub symbol: String,
}

/// The functions of `ir`, in document order.
pub fn functions(ir: &Ir) -> Vec<Function> {
    let model = ir.model();
    let mut out = Vec::new();
    let mut stack = vec![model.root];
    while let Some(op) = stack.pop() {
        let info = &model.ops[op as usize];
        if let (Some(symbol), Some(&body)) = (&info.symbol, info.regions.first())
            && info.traits & op_traits::SYMBOL_TABLE == 0
            && ir.region_has_blocks(body)
        {
            out.push(Function {
                op,
                body,
                symbol: symbol.clone(),
            });
            continue;
        }
        // Children in reverse, so they pop in document order.
        for region in info.regions.iter().rev() {
            for block in model.regions[*region as usize].blocks.iter().rev() {
                stack.extend(model.blocks[*block as usize].ops.iter().rev());
            }
        }
    }
    out
}

/// The control flow of one region's blocks. Blocks are numbered by their
/// place in the region (`blocks[i]` is the model's block of block `i`).
pub struct Cfg {
    pub blocks: Vec<u32>,
    pub succ: Vec<Vec<usize>>,
    pub pred: Vec<Vec<usize>>,
    /// Immediate dominators (the entry is its own); `None` where the entry
    /// does not reach.
    pub idom: Vec<Option<usize>>,
    /// Immediate post-dominators; `None` for blocks whose paths to an exit
    /// split for good (or that reach none), and for the exits themselves.
    pub ipdom: Vec<Option<usize>>,
    /// Natural loops, by header in region order.
    pub loops: Vec<Loop>,
    /// The innermost loop of each block.
    pub innermost: Vec<Option<usize>>,
}

pub struct Loop {
    pub header: usize,
    /// Whether each block of the region is in the loop.
    member: Vec<bool>,
    pub parent: Option<usize>,
    /// 1 for an outermost loop.
    pub depth: usize,
    /// The blocks jumping back to the header.
    pub latches: Vec<usize>,
}

impl Loop {
    pub fn contains(&self, block: usize) -> bool {
        self.member.get(block).copied().unwrap_or(false)
    }

    /// The loop's blocks, in region order.
    pub fn blocks(&self) -> impl Iterator<Item = usize> + '_ {
        self.member
            .iter()
            .enumerate()
            .filter_map(|(block, &member)| member.then_some(block))
    }
}

impl Cfg {
    /// The control flow of the blocks of region `region`.
    pub fn of(ir: &Ir, region: u32) -> Cfg {
        let model = ir.model();
        let blocks = model.regions[region as usize].blocks.clone();
        let index: HashMap<u32, usize> = blocks.iter().enumerate().map(|(i, &b)| (b, i)).collect();
        let succ: Vec<Vec<usize>> = blocks
            .iter()
            .map(|&block| {
                let mut out: Vec<usize> = Vec::new();
                for &op in &model.blocks[block as usize].ops {
                    for target in &model.ops[op as usize].successors {
                        if let Some(&to) = index.get(target)
                            && !out.contains(&to)
                        {
                            out.push(to);
                        }
                    }
                }
                out
            })
            .collect();
        let n = blocks.len();
        let mut pred = vec![Vec::new(); n];
        for (from, targets) in succ.iter().enumerate() {
            for &to in targets {
                pred[to].push(from);
            }
        }
        let idom = dominators(&succ, &pred, 0);

        // Post-dominators: dominators of the reversed graph, from a virtual
        // exit `n` that every returning block leads to. Paths that end in a
        // trap or panic (no successors, no return) do not count, so a
        // branch that may panic still merges where its normal paths do.
        let returns = |block: usize| {
            model.blocks[blocks[block] as usize]
                .ops
                .last()
                .is_some_and(|&op| {
                    matches!(
                        sem::base_name(&model.ops[op as usize].opid),
                        "return" | "ret"
                    )
                })
        };
        let any_returns = (0..n).any(|b| succ[b].is_empty() && returns(b));
        let mut rsucc: Vec<Vec<usize>> = pred.clone();
        rsucc.push(Vec::new());
        let mut rpred: Vec<Vec<usize>> = succ.clone();
        rpred.push(Vec::new());
        for (block, targets) in succ.iter().enumerate() {
            if targets.is_empty() && (returns(block) || !any_returns) {
                rsucc[n].push(block);
                rpred[block].push(n);
            }
        }
        let ripdom = dominators(&rsucc, &rpred, n);
        let ipdom = (0..n)
            .map(|block| ripdom[block].filter(|&p| p != n))
            .collect();

        let (loops, innermost) = natural_loops(&succ, &pred, &idom);
        Cfg {
            blocks,
            succ,
            pred,
            idom,
            ipdom,
            loops,
            innermost,
        }
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// The loops holding `block`, innermost first.
    pub fn loops_of(&self, block: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut at = self.innermost[block];
        while let Some(l) = at {
            out.push(l);
            at = self.loops[l].parent;
        }
        out
    }

    /// The loop headed by `block`, if it heads one.
    pub fn loop_headed_by(&self, block: usize) -> Option<usize> {
        self.loops.iter().position(|l| l.header == block)
    }

    /// The blocks outside loop `l` that it jumps to, in region order.
    pub fn exits(&self, l: usize) -> Vec<usize> {
        let mut out = Vec::new();
        for block in self.loops[l].blocks() {
            for &to in &self.succ[block] {
                if !self.loops[l].contains(to) && !out.contains(&to) {
                    out.push(to);
                }
            }
        }
        out.sort_unstable();
        out
    }
}

/// Immediate dominators from `entry` (Cooper, Harvey and Kennedy), by block
/// index; `None` for a block `entry` does not reach.
pub fn dominators(
    successors: &[Vec<usize>],
    predecessors: &[Vec<usize>],
    entry: usize,
) -> Vec<Option<usize>> {
    let n = successors.len();
    if n == 0 {
        return Vec::new();
    }
    // Reverse postorder from the entry.
    let mut postorder = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    let mut stack = vec![(entry, 0usize)];
    seen[entry] = true;
    while let Some((block, next)) = stack.pop() {
        if let Some(&succ) = successors[block].get(next) {
            stack.push((block, next + 1));
            if !seen[succ] {
                seen[succ] = true;
                stack.push((succ, 0));
            }
        } else {
            postorder.push(block);
        }
    }
    let mut rank = vec![usize::MAX; n];
    for (i, &block) in postorder.iter().enumerate() {
        rank[block] = i;
    }
    let mut idom: Vec<Option<usize>> = vec![None; n];
    idom[entry] = Some(entry);
    let intersect = |idom: &[Option<usize>], mut a: usize, mut b: usize| {
        while a != b {
            while rank[a] < rank[b] {
                a = idom[a].expect("processed");
            }
            while rank[b] < rank[a] {
                b = idom[b].expect("processed");
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &block in postorder.iter().rev() {
            if block == entry {
                continue;
            }
            let mut new = None;
            for &pred in &predecessors[block] {
                if idom[pred].is_none() {
                    continue;
                }
                new = Some(match new {
                    None => pred,
                    Some(current) => intersect(&idom, pred, current),
                });
            }
            if new.is_some() && idom[block] != new {
                idom[block] = new;
                changed = true;
            }
        }
    }
    idom
}

/// The natural loops (one per header: the header and every block reaching
/// a back edge's source without passing it), with their nesting, and each
/// block's innermost loop.
fn natural_loops(
    succ: &[Vec<usize>],
    pred: &[Vec<usize>],
    idom: &[Option<usize>],
) -> (Vec<Loop>, Vec<Option<usize>>) {
    let n = succ.len();
    let dominates = |a: usize, mut b: usize| loop {
        if a == b {
            return true;
        }
        match idom[b] {
            Some(parent) if parent != b => b = parent,
            _ => return false,
        }
    };
    let mut loops: Vec<Loop> = Vec::new();
    for header in 0..n {
        let latches: Vec<usize> = pred[header]
            .iter()
            .copied()
            .filter(|&from| idom[from].is_some() && dominates(header, from))
            .collect();
        if latches.is_empty() {
            continue;
        }
        let mut member = vec![false; n];
        member[header] = true;
        let mut work = latches.clone();
        while let Some(block) = work.pop() {
            if !member[block] {
                member[block] = true;
                work.extend(pred[block].iter().copied());
            }
        }
        loops.push(Loop {
            header,
            member,
            parent: None,
            depth: 1,
            latches,
        });
    }
    // A loop's parent is the smallest other loop holding its header.
    let size = |l: &Loop| l.member.iter().filter(|&&m| m).count();
    let sizes: Vec<usize> = loops.iter().map(size).collect();
    for l in 0..loops.len() {
        let header = loops[l].header;
        loops[l].parent = (0..loops.len())
            .filter(|&outer| outer != l && loops[outer].member[header] && sizes[outer] > sizes[l])
            .min_by_key(|&outer| sizes[outer]);
    }
    for l in 0..loops.len() {
        let mut depth = 1;
        let mut at = loops[l].parent;
        while let Some(outer) = at {
            depth += 1;
            at = loops[outer].parent;
        }
        loops[l].depth = depth;
    }
    let mut innermost: Vec<Option<usize>> = vec![None; n];
    for (block, slot) in innermost.iter_mut().enumerate() {
        *slot = (0..loops.len())
            .filter(|&l| loops[l].member[block])
            .max_by_key(|&l| loops[l].depth);
    }
    (loops, innermost)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(edges: &[(usize, usize)], n: usize) -> (Vec<Vec<usize>>, Vec<Vec<usize>>) {
        let mut succ = vec![Vec::new(); n];
        let mut pred = vec![Vec::new(); n];
        for &(a, b) in edges {
            succ[a].push(b);
            pred[b].push(a);
        }
        (succ, pred)
    }

    #[test]
    fn dominators_of_a_loop_in_a_diamond() {
        // 0 -> 1 -> {2, 3} -> 4 -> 1 | 5
        let (succ, pred) = graph(&[(0, 1), (1, 2), (1, 3), (2, 4), (3, 4), (4, 1), (4, 5)], 6);
        let idom = dominators(&succ, &pred, 0);
        assert_eq!(idom, [Some(0), Some(0), Some(1), Some(1), Some(1), Some(4)]);
        let (loops, innermost) = natural_loops(&succ, &pred, &idom);
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].header, 1);
        assert_eq!(loops[0].latches, [4]);
        assert_eq!(loops[0].blocks().collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(innermost, [None, Some(0), Some(0), Some(0), Some(0), None]);
    }

    #[test]
    fn nested_loops_know_their_parents() {
        // 0 -> 1 -> 2 -> 3 -> 2 | 4 -> 1 | 5
        let (succ, pred) = graph(&[(0, 1), (1, 2), (2, 3), (3, 2), (3, 4), (4, 1), (4, 5)], 6);
        let idom = dominators(&succ, &pred, 0);
        let (loops, innermost) = natural_loops(&succ, &pred, &idom);
        let outer = loops.iter().position(|l| l.header == 1).unwrap();
        let inner = loops.iter().position(|l| l.header == 2).unwrap();
        assert_eq!(loops[inner].parent, Some(outer));
        assert_eq!(loops[inner].depth, 2);
        assert_eq!(innermost[3], Some(inner));
        assert_eq!(innermost[4], Some(outer));
    }
}

#[cfg(test)]
mod view_tests;
