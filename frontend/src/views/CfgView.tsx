import { useEffect, useMemo, useRef, useState } from "react";
import { instance, type Viz } from "@viz-js/viz";

import { structureView } from "../api/client";
import type { Structure } from "../api/protocol";
import { type SnapshotProfile, compact, heatLevel, percent, rangeCycles, sumLines } from "../profile";
import { PassStepper } from "./PassStepper";
import { useWheel, wheelZoom } from "./wheelZoom";

type CfgViewProps = {
  /** The server's id of the shown snapshot, once it has it. */
  irId: string | null;
  /** The shown snapshot's measured profile, if any: blocks are heated by it. */
  profile: SnapshotProfile | null;
  /** The shown snapshot, for the toolbar. */
  snapshot?: string;
  /** Show line `line` of the shown snapshot in the Text view. */
  onShowInText: (line: number) => void;
  /** The shown snapshot, how many the trace has, and showing another. */
  step: number;
  count: number;
  onStepChange: (step: number) => void;
};

/** Graphviz, loaded once. */
let vizPromise: Promise<Viz> | null = null;
function viz() {
  vizPromise ??= instance();
  return vizPromise;
}

/** More visible nodes than this, and inner loops start collapsed. */
const MAX_NODES = 70;
/** Statements shown in a block; the rest in the side panel. */
const MAX_LINES = 7;
const MAX_LINE = 60;

const HEAT = ["#1f2329", "#3b2d20", "#55361d", "#734018", "#924814", "#b24f0e"];
const EDGE_COLOR: Record<string, string> = {
  back: "#5b9bd5",
  exit: "#d4934a",
  true: "#58a86e",
  false: "#c46161",
  jump: "#7b8494"
};

type View = { x: number; y: number; k: number };

export function CfgView({ irId, profile, snapshot, onShowInText, step, count, onStepChange }: CfgViewProps) {
  /** The chosen function; `null` until chosen (then the hottest). */
  const [fn, setFn] = useState<string | null>(null);
  const [structure, setStructure] = useState<Structure | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  /** Loops collapsed or expanded by hand, by their header's label. */
  const [choice, setChoice] = useState<Map<string, boolean>>(new Map());
  const [selected, setSelected] = useState<number | null>(null);
  const [svgText, setSvgText] = useState<string | null>(null);
  const [view, setView] = useState<View>({ x: 0, y: 0, k: 1 });
  const canvasRef = useRef<HTMLDivElement | null>(null);
  const drag = useRef<{ x: number; y: number; view: View; moved: boolean } | null>(null);

  // Without a choice, the hottest function (with a profile), else the
  // server's (the largest).
  const hottest = useMemo(() => {
    if (!profile || !structure) return null;
    let best: string | null = null;
    let bestCycles = 0;
    for (const f of structure.functions) {
      const cycles = rangeCycles(profile, f.firstLine, f.lastLine);
      if (cycles > bestCycles) {
        best = f.symbol;
        bestCycles = cycles;
      }
    }
    return best;
  }, [profile, structure]);
  const wanted = fn ?? hottest;

  useEffect(() => {
    if (!irId) {
      setMessage("Reading the snapshot…");
      return;
    }
    let live = true;
    let timer: number | undefined;
    const load = () =>
      structureView(irId, wanted)
        .then((response) => {
          if (!live) return;
          if (response.status === "ready") {
            setStructure(response.structure);
            setMessage(response.partial ?? null);
          } else {
            setStructure(null);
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
  }, [irId, wanted]);

  // Cycles of each block and loop.
  const heat = useMemo(() => {
    if (!structure || !profile) return null;
    const blocks = structure.blocks.map((b) => sumLines(profile, b.ir)?.cycles ?? 0);
    const loops = structure.loops.map((l) => l.blocks.reduce((sum, b) => sum + blocks[b], 0));
    const max = blocks.reduce((m, c) => Math.max(m, c), 0);
    return { blocks, loops, max, total: profile.total };
  }, [structure, profile]);

  // Which loops are collapsed: by hand, else the deepest ones while the
  // graph has too many nodes.
  const collapsed = useMemo(() => {
    if (!structure) return new Set<number>();
    const manual = withChoices(structure, new Set(), choice);
    if (visibleNodes(structure, manual) <= MAX_NODES) return manual;
    const maxDepth = structure.loops.reduce((m, l) => Math.max(m, l.depth), 0);
    let auto = manual;
    for (let depth = maxDepth; depth >= 1; depth--) {
      const base = new Set<number>();
      structure.loops.forEach((l, i) => {
        if (l.depth >= depth) base.add(i);
      });
      auto = withChoices(structure, base, choice);
      if (visibleNodes(structure, auto) <= MAX_NODES) break;
    }
    return auto;
  }, [structure, choice]);

  const dot = useMemo(() => (structure ? toDot(structure, collapsed, heat) : null), [structure, collapsed, heat]);

  useEffect(() => {
    if (!dot) {
      setSvgText(null);
      return;
    }
    let live = true;
    viz()
      .then((v) => {
        if (!live) return;
        const svg = v.renderString(dot, { format: "svg" });
        setSvgText(svg);
      })
      .catch((err: unknown) => live && setMessage(err instanceof Error ? err.message : String(err)));
    return () => {
      live = false;
    };
  }, [dot]);

  // Fit a new function in the canvas.
  const fitKey = structure?.symbol ?? "";
  useEffect(() => {
    setView({ x: 0, y: 0, k: 1 });
    setSelected(null);
  }, [fitKey]);
  useEffect(() => {
    const canvas = canvasRef.current;
    const svg = canvas?.querySelector("svg");
    if (!canvas || !svg || view.k !== 1 || view.x !== 0 || view.y !== 0) return;
    // The whole graph if it reads at that size, else the hottest block
    // (or the entry) at a size that reads.
    let hot = 0;
    if (heat) heat.blocks.forEach((c, b) => c > heat.blocks[hot] && (hot = b));
    // A block in a collapsed loop: the loop.
    const inLoop = structure ? collapsedLoopOf(structure, collapsed, hot) : null;
    focus(canvas, svg, inLoop === null ? `block-${hot}` : `loop-${inLoop}`, setView);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [svgText]);

  useWheel(canvasRef, (event) => {
    const factor = wheelZoom(event, true);
    const canvas = canvasRef.current;
    if (factor === null || !canvas) return;
    event.preventDefault();
    const rect = canvas.getBoundingClientRect();
    const px = event.clientX - rect.left;
    const py = event.clientY - rect.top;
    setView((v) => {
      const k = Math.min(4, Math.max(0.05, v.k / factor));
      return { k, x: px - ((px - v.x) * k) / v.k, y: py - ((py - v.y) * k) / v.k };
    });
  });

  const toggleLoop = (l: number) => {
    if (!structure) return;
    const key = structure.blocks[structure.loops[l].header].fullLabel;
    setChoice((current) => {
      const next = new Map(current);
      next.set(key, !collapsed.has(l));
      return next;
    });
  };

  const onClick = (event: React.MouseEvent) => {
    if (drag.current?.moved) return;
    const target = event.target as Element;
    const node = target.closest("g.node");
    const cluster = target.closest("g.cluster");
    const id = node?.getAttribute("id") ?? cluster?.getAttribute("id") ?? "";
    const block = id.match(/^block-(\d+)$/);
    const loop = id.match(/^loop-(\d+)$/);
    if (block) setSelected(Number(block[1]));
    else if (loop) toggleLoop(Number(loop[1]));
    else setSelected(null);
  };

  const block = structure && selected !== null ? structure.blocks[selected] : null;
  const firstIr = block?.ir[0];

  return (
    <section className="cfg2-view">
      <div className="program-toolbar">
        <div className="flame-title">
          CFG{structure ? ` · ${structure.name}` : ""}
          <span className="flame-total">
            {snapshot ? ` · ${snapshot}` : ""}
            {structure ? ` · ${structure.blocks.length} blocks · ${structure.loops.length} loops` : ""}
          </span>
        </div>
        {structure ? (
          <label className="program-function">
            <span>Function</span>
            <select value={structure.symbol ?? ""} onChange={(event) => setFn(event.currentTarget.value)}>
              {structure.functions.map((f) => (
                <option key={f.symbol} value={f.symbol} title={f.symbol}>
                  {f.name}
                  {profile ? ` · ${percent(rangeCycles(profile, f.firstLine, f.lastLine), profile.total)}` : ""}
                  {` · ${f.blocks} blocks`}
                </option>
              ))}
            </select>
          </label>
        ) : null}
        <div className="cfg2-actions">
          <button type="button" onClick={() => setChoice(new Map(structure?.loops.map((_, i) => [loopKey(structure, i), false]) ?? []))}>
            Expand all
          </button>
          <button type="button" onClick={() => setChoice(new Map(structure?.loops.map((_, i) => [loopKey(structure, i), true]) ?? []))}>
            Collapse all
          </button>
          <button
            type="button"
            onClick={() => {
              const canvas = canvasRef.current;
              const svg = canvas?.querySelector("svg");
              if (canvas && svg) fit(canvas, svg, setView);
            }}
          >
            Fit
          </button>
        </div>
        <PassStepper step={step} count={count} onStep={onStepChange} />
      </div>
      {message ? <div className="flame-note">{message}</div> : null}
      <div className="cfg2-body">
        <div
          className="cfg2-canvas"
          ref={canvasRef}
          onMouseDown={(event) => {
            if (event.button !== 0) return;
            drag.current = { x: event.clientX, y: event.clientY, view, moved: false };
          }}
          onMouseMove={(event) => {
            const d = drag.current;
            if (!d) return;
            const dx = event.clientX - d.x;
            const dy = event.clientY - d.y;
            if (Math.abs(dx) + Math.abs(dy) > 3) d.moved = true;
            if (d.moved) setView({ ...d.view, x: d.view.x + dx, y: d.view.y + dy });
          }}
          onMouseUp={(event) => {
            onClick(event);
            drag.current = null;
          }}
          onMouseLeave={() => {
            drag.current = null;
          }}
        >
          {svgText ? (
            <div
              className="cfg2-graph"
              style={{ transform: `translate(${view.x}px, ${view.y}px) scale(${view.k})` }}
              dangerouslySetInnerHTML={{ __html: svgText }}
            />
          ) : !message ? (
            <div className="flame-message program-message">Laying out the graph…</div>
          ) : null}
        </div>
        <aside className="cfg2-side">
          {block && selected !== null ? (
            <div className="cfg2-block">
              <h3>
                {block.label}
                {heat ? <span> · {percent(heat.blocks[selected], heat.total)}</span> : null}
              </h3>
              <div className="cfg2-meta">
                {block.fullLabel} · {block.ops} ops
                {heat && heat.blocks[selected] > 0 ? ` · ${compact(heat.blocks[selected])} cycles` : ""}
              </div>
              <pre>{[...block.lines, block.exit ? `→ ${block.exit}` : ""].filter(Boolean).join("\n") || "(no statements)"}</pre>
              {firstIr ? (
                <button type="button" onClick={() => onShowInText(firstIr)}>
                  Show in Text
                </button>
              ) : null}
            </div>
          ) : (
            <div className="cfg2-hint">Click a block for its code; click a loop's label to collapse it, a collapsed loop to open it. Scroll to zoom, drag to pan.</div>
          )}
          {structure && structure.loops.length > 0 ? (
            <div className="cfg2-loops">
              <h4>Loops</h4>
              {loopOrder(structure).map((l) => {
                const loop = structure.loops[l];
                return (
                  <label key={l} className="cfg2-loop" style={{ paddingLeft: `${(loop.depth - 1) * 14 + 4}px` }}>
                    <input type="checkbox" checked={!collapsed.has(l)} onChange={() => toggleLoop(l)} />
                    <span className="cfg2-loop-head">{loop.head}</span>
                    <span className="cfg2-loop-meta">
                      {structure.blocks[loop.header].label}
                      {heat ? ` · ${percent(heat.loops[l], heat.total)}` : ""}
                    </span>
                  </label>
                );
              })}
            </div>
          ) : null}
        </aside>
      </div>
    </section>
  );
}

function loopKey(structure: Structure, l: number) {
  return structure.blocks[structure.loops[l].header].fullLabel;
}

/** Loops chosen by hand, on top of `base`. */
function withChoices(structure: Structure, base: Set<number>, choice: Map<string, boolean>) {
  const out = new Set(base);
  structure.loops.forEach((_, i) => {
    const c = choice.get(loopKey(structure, i));
    if (c === true) out.add(i);
    if (c === false) out.delete(i);
  });
  return out;
}

/** The outermost collapsed loop holding block `b`, if any. */
function collapsedLoopOf(structure: Structure, collapsed: Set<number>, b: number): number | null {
  let at = structure.blocks[b].innermost;
  let found: number | null = null;
  while (at !== undefined && at !== null) {
    if (collapsed.has(at)) found = at;
    at = structure.loops[at].parent;
  }
  return found;
}

function visibleNodes(structure: Structure, collapsed: Set<number>) {
  const nodes = new Set<string>();
  structure.blocks.forEach((_, b) => {
    const l = collapsedLoopOf(structure, collapsed, b);
    nodes.add(l === null ? `B${b}` : `L${l}`);
  });
  return nodes.size;
}

/** Loops outermost first, each followed by the loops inside it. */
function loopOrder(structure: Structure): number[] {
  const out: number[] = [];
  const children = (parent: number | undefined) =>
    structure.loops
      .map((l, i) => ({ l, i }))
      .filter(({ l }) => (l.parent ?? undefined) === parent)
      .sort((a, b) => a.l.header - b.l.header)
      .map(({ i }) => i);
  const walk = (parent: number | undefined) => {
    for (const i of children(parent)) {
      out.push(i);
      walk(i);
    }
  };
  walk(undefined);
  return out;
}

function quote(text: string) {
  return text.replace(/\\/g, "\\\\").replace(/"/g, '\\"');
}

function clip(text: string) {
  return text.length > MAX_LINE ? `${text.slice(0, MAX_LINE - 1)}…` : text;
}

/** The graph in Graphviz's language: loops as nested clusters (or one node
 * when collapsed), blocks with their statements. */
function toDot(
  structure: Structure,
  collapsed: Set<number>,
  heat: { blocks: number[]; loops: number[]; max: number; total: number } | null
): string {
  const out: string[] = [];
  out.push("digraph cfg {");
  out.push(
    '  graph [rankdir=TB, nodesep=0.3, ranksep=0.42, bgcolor="transparent", fontname="Helvetica", fontsize=11, fontcolor="#9cdcfe", labeljust=l, pad=0.3];'
  );
  out.push(
    '  node [shape=box, style="rounded,filled", fontname="Courier", fontsize=10, fillcolor="#1f2329", color="#3b4250", fontcolor="#e5e7eb", margin="0.14,0.07"];'
  );
  out.push('  edge [color="#7b8494", arrowsize=0.6, penwidth=1.1];');
  const share = (cycles: number) => (heat ? `  ·  ${percent(cycles, heat.total)}` : "");
  const blockNode = (b: number, indent: string) => {
    const block = structure.blocks[b];
    const lines = block.lines.slice(0, MAX_LINES).map(clip);
    if (block.lines.length > MAX_LINES) lines.push(`… ${block.lines.length - MAX_LINES} more`);
    if (block.exit) lines.push(clip(`→ ${block.exit}`));
    const title = `${block.label}${heat && heat.blocks[b] > 0 ? share(heat.blocks[b]) : ""}`;
    const label = [title, ...lines].map((l) => `${quote(l)}\\l`).join("");
    const level = heat ? heatLevel(heat.blocks[b], heat.max) : 0;
    const entry = b === 0 ? ', penwidth=2, color="#9cdcfe"' : "";
    out.push(`${indent}B${b} [id="block-${b}", label="${label}", fillcolor="${HEAT[level]}"${entry}];`);
  };
  const loopNode = (l: number, indent: string) => {
    const loop = structure.loops[l];
    const count = loop.blocks.length;
    const ops = loop.blocks.reduce((s, b) => s + structure.blocks[b].ops, 0);
    const lines = [
      `${loop.head}  ⊞`,
      `${structure.blocks[loop.header].label} · ${count} blocks · ${ops} ops${heat ? share(heat.loops[l]) : ""}`
    ];
    const level = heat ? heatLevel(heat.loops[l], Math.max(heat.max, ...heat.loops)) : 0;
    out.push(
      `${indent}L${l} [id="loop-${l}", label="${lines.map((x) => `${quote(clip(x))}\\l`).join("")}", shape=box, style="rounded,filled,bold", color="#5b9bd5", fillcolor="${HEAT[level]}"];`
    );
  };
  // Clusters, outermost first.
  const placed = new Set<number>();
  const cluster = (l: number, indent: string) => {
    if (collapsed.has(l)) {
      loopNode(l, indent);
      return;
    }
    const loop = structure.loops[l];
    const label = `${loop.head}  ·  ${structure.blocks[loop.header].label}${heat ? share(heat.loops[l]) : ""}  ⊟`;
    const shade = ["#1a2230", "#1c2738", "#1e2c40", "#203148", "#223650"][Math.min(loop.depth - 1, 4)];
    out.push(`${indent}subgraph cluster_L${l} {`);
    out.push(
      `${indent}  id="loop-${l}"; label="${quote(label)}"; style="rounded,filled"; color="#2f5f86"; fillcolor="${shade}"; penwidth=1.3;`
    );
    for (const b of loop.blocks) {
      if (structure.blocks[b].innermost === l) {
        blockNode(b, `${indent}  `);
        placed.add(b);
      }
    }
    structure.loops.forEach((inner, i) => {
      if (inner.parent === l) cluster(i, `${indent}  `);
    });
    out.push(`${indent}}`);
  };
  structure.loops.forEach((loop, l) => {
    if (loop.parent === undefined || loop.parent === null) cluster(l, "  ");
  });
  structure.blocks.forEach((block, b) => {
    if (block.innermost === undefined || block.innermost === null) blockNode(b, "  ");
  });
  // Edges between what is shown; inside a collapsed loop they vanish.
  const node = (b: number) => {
    const l = collapsedLoopOf(structure, collapsed, b);
    return l === null ? `B${b}` : `L${l}`;
  };
  const seen = new Set<string>();
  for (const edge of structure.edges) {
    const from = node(edge.from);
    const to = node(edge.to);
    if (from === to) continue;
    const key = `${from}->${to}`;
    if (seen.has(key)) continue;
    seen.add(key);
    const style = edge.kind === "back" ? ", style=dashed" : "";
    out.push(`  ${from} -> ${to} [color="${EDGE_COLOR[edge.kind]}"${style}];`);
  }
  out.push("}");
  return out.join("\n");
}

/** Smallest scale the blocks' text reads at. */
const READABLE = 0.6;

/** The whole graph when it fits readably, else the node with id `id`
 * centered. */
function focus(canvas: HTMLElement, svg: SVGSVGElement, id: string, setView: (v: View) => void) {
  const width = svg.width.baseVal.value || svg.getBoundingClientRect().width;
  const height = svg.height.baseVal.value || svg.getBoundingClientRect().height;
  if (!width || !height) return;
  const k = Math.min(1.2, (canvas.clientWidth - 24) / width, (canvas.clientHeight - 24) / height);
  const node = svg.querySelector(`#${id}`);
  if (k >= READABLE || !node) {
    fit(canvas, svg, setView);
    return;
  }
  // Under no transform yet: the node's place in the graph.
  const graph = svg.getBoundingClientRect();
  const box = node.getBoundingClientRect();
  const cx = box.left - graph.left + box.width / 2;
  const cy = box.top - graph.top + box.height / 2;
  const scale = 0.9;
  setView({ k: scale, x: canvas.clientWidth / 2 - cx * scale, y: canvas.clientHeight / 2 - cy * scale });
}

/** Scale and place the graph to fit the canvas. */
function fit(canvas: HTMLElement, svg: SVGSVGElement, setView: (v: View) => void) {
  const width = svg.width.baseVal.value || svg.getBoundingClientRect().width;
  const height = svg.height.baseVal.value || svg.getBoundingClientRect().height;
  if (!width || !height) return;
  const k = Math.min(1.2, (canvas.clientWidth - 24) / width, (canvas.clientHeight - 24) / height);
  setView({ k, x: (canvas.clientWidth - width * k) / 2, y: 12 });
}
