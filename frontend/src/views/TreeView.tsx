import { useEffect, useMemo, useState } from "react";

import { outlineView } from "../api/client";
import type { Structure } from "../api/protocol";
import { type SnapshotProfile, compact, percent, sumLines } from "../profile";
import { PassStepper } from "./PassStepper";

type TreeViewProps = {
  /** The server's id of the shown snapshot, once it has it. */
  irId: string | null;
  /** The shown snapshot's measured profile, if any. */
  profile: SnapshotProfile | null;
  snapshot?: string;
  /** Show line `line` of the shown snapshot in the Text view. */
  onShowInText: (line: number) => void;
  /** The shown snapshot, how many the trace has, and showing another. */
  step: number;
  count: number;
  onStepChange: (step: number) => void;
};

/** A row of the outline: a function, loop, block or statement. */
type Node = {
  key: string;
  kind: "function" | "loop" | "block" | "statement";
  label: string;
  detail: string;
  cycles: number;
  /** The snapshot line to show for it. */
  line?: number;
  children: Node[];
};

export function TreeView({ irId, profile, snapshot, onShowInText, step, count, onStepChange }: TreeViewProps) {
  const [functions, setFunctions] = useState<Structure[] | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  /** Rows opened or closed by hand, by key. */
  const [open, setOpen] = useState<Map<string, boolean>>(new Map());
  const [query, setQuery] = useState("");
  const [selected, setSelected] = useState<string | null>(null);

  useEffect(() => {
    if (!irId) {
      setMessage("Reading the snapshot…");
      return;
    }
    let live = true;
    let timer: number | undefined;
    const load = () =>
      outlineView(irId)
        .then((response) => {
          if (!live) return;
          if (response.status === "ready") {
            setFunctions(response.functions);
            setMessage(response.partial ?? null);
          } else {
            setFunctions(null);
            setMessage(response.message);
            if (response.status === "pending") timer = window.setTimeout(load, 1500);
          }
        })
        .catch((err: unknown) => live && setMessage(err instanceof Error ? err.message : String(err)));
    load();
    return () => {
      live = false;
      window.clearTimeout(timer);
    };
  }, [irId]);

  const roots = useMemo(() => (functions ? functions.map((f) => functionNode(f, profile)) : []), [functions, profile]);
  const total = profile?.total ?? 0;

  // Open by default: the hottest function (else the first) and its loops.
  const defaultOpen = useMemo(() => {
    const out = new Set<string>();
    const first = [...roots].sort((a, b) => b.cycles - a.cycles)[0];
    if (!first) return out;
    out.add(first.key);
    const walk = (node: Node) => {
      for (const child of node.children) {
        if (child.kind === "loop") {
          out.add(child.key);
          walk(child);
        }
      }
    };
    walk(first);
    return out;
  }, [roots]);

  const needle = query.trim().toLowerCase();
  // With a search: the matching rows and the rows holding them.
  const visible = useMemo(() => {
    if (!needle) return null;
    const keep = new Set<string>();
    const walk = (node: Node): boolean => {
      let any = node.label.toLowerCase().includes(needle) || node.detail.toLowerCase().includes(needle);
      for (const child of node.children) any = walk(child) || any;
      if (any) keep.add(node.key);
      return any;
    };
    roots.forEach(walk);
    return keep;
  }, [roots, needle]);

  const isOpen = (node: Node) =>
    visible ? visible.has(node.key) : (open.get(node.key) ?? defaultOpen.has(node.key));

  const rows: Array<{ node: Node; depth: number }> = [];
  const add = (node: Node, depth: number) => {
    if (visible && !visible.has(node.key)) return;
    rows.push({ node, depth });
    if (isOpen(node)) node.children.forEach((child) => add(child, depth + 1));
  };
  roots.forEach((root) => add(root, 0));

  return (
    <section className="outline-view">
      <div className="program-toolbar">
        <div className="flame-title">
          Tree{snapshot ? ` · ${snapshot}` : ""}
          {functions ? <span className="flame-total"> · {functions.length} functions</span> : null}
        </div>
        <input
          className="flame-search"
          placeholder="Search functions, loops, blocks, code…"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
        />
        <div className="cfg2-actions">
          <button type="button" onClick={() => setOpen(new Map(allKeys(roots).map((k) => [k, true])))}>
            Expand all
          </button>
          <button type="button" onClick={() => setOpen(new Map(allKeys(roots).map((k) => [k, false])))}>
            Collapse all
          </button>
        </div>
        <PassStepper step={step} count={count} onStep={onStepChange} />
      </div>
      {message ? <div className="flame-note">{message}</div> : null}
      <div className="outline-rows" role="tree">
        {rows.map(({ node, depth }) => {
          const share = total > 0 ? node.cycles / total : 0;
          return (
            <div
              key={node.key}
              role="treeitem"
              aria-expanded={node.children.length ? isOpen(node) : undefined}
              className={`outline-row kind-${node.kind}${selected === node.key ? " selected" : ""}`}
              style={{ paddingLeft: `${depth * 18 + 8}px` }}
              onClick={() => {
                setSelected(node.key);
                if (node.children.length) setOpen((m) => new Map(m).set(node.key, !isOpen(node)));
              }}
              onDoubleClick={() => node.line && onShowInText(node.line)}
              title={node.line ? "Double-click: show its IR in the Text view" : undefined}
            >
              <span className="outline-caret">{node.children.length ? (isOpen(node) ? "▾" : "▸") : ""}</span>
              <span className="outline-label">{node.label}</span>
              <span className="outline-detail">{node.detail}</span>
              {total > 0 && node.cycles > 0 ? (
                <span className="outline-heat" title={`${compact(node.cycles)} cycles`}>
                  <span className="outline-bar" style={{ width: `${Math.max(2, share * 100)}%` }} />
                  <span className="outline-share">{percent(node.cycles, total)}</span>
                </span>
              ) : null}
            </div>
          );
        })}
      </div>
    </section>
  );
}

function allKeys(nodes: Node[]): string[] {
  const out: string[] = [];
  const walk = (node: Node) => {
    if (node.children.length) out.push(node.key);
    node.children.forEach(walk);
  };
  nodes.forEach(walk);
  return out;
}

/** A function as rows: its loop nest, each loop with its blocks, each block
 * with its statements. */
function functionNode(f: Structure, profile: SnapshotProfile | null): Node {
  const fkey = `fn:${f.symbol ?? f.name}`;
  const blockCycles = f.blocks.map((b) => (profile ? (sumLines(profile, b.ir)?.cycles ?? 0) : 0));
  const blockNode = (b: number): Node => {
    const block = f.blocks[b];
    const statements: Node[] = block.lines.map((text, i) => ({
      key: `${fkey}:${block.fullLabel}:${i}`,
      kind: "statement",
      label: text,
      detail: "",
      cycles: 0,
      line: block.lineIr[i] || undefined,
      children: []
    }));
    if (block.exit) {
      statements.push({
        key: `${fkey}:${block.fullLabel}:exit`,
        kind: "statement",
        label: `→ ${block.exit}`,
        detail: "",
        cycles: 0,
        line: block.ir[block.ir.length - 1],
        children: []
      });
    }
    return {
      key: `${fkey}:${block.fullLabel}`,
      kind: "block",
      label: block.label,
      detail: `${block.ops} ops${block.lines[0] ? ` · ${block.lines[0]}` : ""}`,
      cycles: blockCycles[b],
      line: block.ir[0],
      children: statements
    };
  };
  const loopNode = (l: number): Node => {
    const loop = f.loops[l];
    return {
      key: `${fkey}:loop:${f.blocks[loop.header].fullLabel}`,
      kind: "loop",
      label: loop.head,
      detail: `${f.blocks[loop.header].label} · ${loop.blocks.length} blocks`,
      cycles: loop.blocks.reduce((sum, b) => sum + blockCycles[b], 0),
      line: f.blocks[loop.header].ir[0],
      children: levelChildren(l)
    };
  };
  /** A level's rows: its loops where their headers are, its own blocks. */
  function levelChildren(level: number | undefined): Node[] {
    const out: Node[] = [];
    f.blocks.forEach((block, b) => {
      const l = f.loops.findIndex((loop) => loop.header === b && (loop.parent ?? undefined) === level);
      if (l >= 0) out.push(loopNode(l));
      if ((block.innermost ?? undefined) === level) out.push(blockNode(b));
    });
    return out;
  }
  const ops = f.blocks.reduce((sum, b) => sum + b.ops, 0);
  return {
    key: fkey,
    kind: "function",
    label: f.name,
    detail: `${f.blocks.length} blocks · ${f.loops.length} loops · ${ops} ops`,
    cycles: blockCycles.reduce((a, b) => a + b, 0),
    line: f.blocks[0]?.ir[0],
    children: levelChildren(undefined)
  };
}
