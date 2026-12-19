import { useEffect, useMemo, useRef, useState } from "react";
import * as monaco from "monaco-editor/esm/vs/editor/editor.api";

import { addIr, programView } from "../api/client";
import type { ProgramDocument, ProgramFunction, ProgramVariant, TraceSnapshot } from "../api/protocol";
import { type SnapshotProfile, compact, heatLevel, percent, rangeCycles, sumLines } from "../profile";
import { THEME, configurePlironMonaco } from "./monacoSetup";
import { PassStepper } from "./PassStepper";

type ProgramViewProps = {
  snapshots: TraceSnapshot[];
  step: number;
  /** The server's id of the shown snapshot, once it has it. */
  irId: string | null;
  /** The shown snapshot's measured profile, if any: lines are heated by it. */
  profile: SnapshotProfile | null;
  /** The shown snapshot, for the toolbar. */
  snapshot: string;
  /** Show line `line` of the shown snapshot in the Text view. */
  onShowInText: (line: number) => void;
  /** Show another snapshot. */
  onStepChange: (step: number) => void;
};

const VARIANTS: Array<{ id: ProgramVariant; label: string; title: string }> = [
  {
    id: "code",
    label: "Code",
    title: "Each function as structured code: loops, ifs, and expressions folded from the ops"
  },
  {
    id: "loops",
    label: "Loops",
    title: "Each function's loop nest: ranges, and what each loop reads, writes, computes and calls"
  },
  {
    id: "dataflow",
    label: "Dataflow",
    title: "What each loop computes, as equations: its recurrences and stores in normal form"
  },
  {
    id: "changes",
    label: "Changes",
    title: "What this snapshot's pass did, by function and loop: ops added, removed and moved"
  }
];

const ALL = "";

/** Per line of a document: its own cycles, and with what its scope holds. */
type LineHeat = { own: number; scope: number | null; runs: number };

export function ProgramView({ snapshots, step, irId, profile, snapshot, onShowInText, onStepChange }: ProgramViewProps) {
  const [variant, setVariant] = useState<ProgramVariant>("code");
  /** The chosen function's symbol; `null` until chosen (then the hottest). */
  const [fn, setFn] = useState<string | null>(null);
  const [doc, setDoc] = useState<ProgramDocument | null>(null);
  const [before, setBefore] = useState<ProgramDocument | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [partial, setPartial] = useState<string | null>(null);
  const [compare, setCompare] = useState(false);
  const [functions, setFunctions] = useState<ProgramFunction[]>([]);
  const containerRef = useRef<HTMLDivElement | null>(null);

  const previous = step > 0 ? snapshots[step - 1] : null;
  const diffing = compare && variant !== "changes" && previous !== null;

  // The function to show: the chosen one, else the hottest (with a
  // profile), else all.
  const shown = useMemo(() => {
    if (fn !== null) return fn;
    if (!profile || functions.length === 0) return ALL;
    let best: ProgramFunction | null = null;
    let bestCycles = 0;
    for (const f of functions) {
      const cycles = functionCycles(profile, f);
      if (cycles > bestCycles) {
        best = f;
        bestCycles = cycles;
      }
    }
    return best?.symbol ?? ALL;
  }, [fn, profile, functions]);

  useEffect(() => {
    if (!irId) {
      setMessage("Reading the snapshot…");
      return;
    }
    let live = true;
    let timer: number | undefined;
    const previousId = previous && (variant === "changes" || diffing) ? addIr(previous.ir) : Promise.resolve(null);
    const load = () =>
      previousId
        .then(async (prevId) => {
          const [current, earlier] = await Promise.all([
            programView(irId, variant, shown || null, prevId),
            diffing && prevId ? programView(prevId, variant, shown || null) : Promise.resolve(null)
          ]);
          if (!live) return;
          if (current.status === "ready") {
            setDoc(current.view);
            setFunctions(current.view.functions);
            setPartial(current.partial ?? null);
            setMessage(current.view.note ?? null);
          } else {
            setDoc(null);
            setMessage(current.message);
            if (current.status === "pending") timer = window.setTimeout(load, 1500);
          }
          setBefore(earlier && earlier.status === "ready" ? earlier.view : null);
        })
        .catch((err: unknown) => live && setMessage(err instanceof Error ? err.message : String(err)));
    load();
    return () => {
      live = false;
      window.clearTimeout(timer);
    };
  }, [irId, variant, shown, diffing, previous]);

  const heat = useMemo(() => (doc && profile ? lineHeat(doc, profile) : null), [doc, profile]);

  // The editor: plain, or the diff against the snapshot before.
  useEffect(() => {
    const container = containerRef.current;
    if (!container || !doc) return;
    configurePlironMonaco();
    const options: monaco.editor.IStandaloneEditorConstructionOptions = {
      readOnly: true,
      automaticLayout: true,
      theme: THEME,
      minimap: { enabled: false },
      scrollBeyondLastLine: false,
      wordWrap: "off",
      folding: true,
      showFoldingControls: "always",
      renderLineHighlight: "line"
    };
    const model = monaco.editor.createModel(doc.text, "rust");
    let editor: monaco.editor.IStandaloneCodeEditor;
    let diff: monaco.editor.IStandaloneDiffEditor | null = null;
    let original: monaco.editor.ITextModel | null = null;
    if (diffing && before) {
      original = monaco.editor.createModel(before.text, "rust");
      diff = monaco.editor.createDiffEditor(container, {
        ...options,
        renderSideBySide: true,
        originalEditable: false,
        hideUnchangedRegions: { enabled: true, contextLineCount: 3, minimumLineCount: 4, revealLineCount: 10 }
      });
      diff.setModel({ original, modified: model });
      editor = diff.getModifiedEditor();
    } else {
      editor = monaco.editor.create(container, { ...options, model });
    }

    const decorations = heat ? heatDecorations(doc, heat, profile!) : [];
    const collection = editor.createDecorationsCollection(decorations);
    const lineAt = (lineNumber: number) => doc.lines[lineNumber - 1];
    const firstIr = (lineNumber: number): number | null => {
      // The line's own IR, else its scope's first.
      const info = lineAt(lineNumber);
      if (info?.ir?.length) return info.ir[0];
      for (let l = lineNumber - 1; l >= 1; l--) {
        const scope = lineAt(l);
        if (scope?.end && scope.end >= lineNumber && scope.ir?.length) return scope.ir[0];
      }
      return null;
    };
    const listener = editor.onMouseDown((event) => {
      if (event.event.detail !== 2 || !event.target.position) return;
      const line = firstIr(event.target.position.lineNumber);
      if (line !== null) onShowInText(line);
    });
    const action = editor.addAction({
      id: "pliron.showInText",
      label: "Show the IR of this line in the Text view",
      contextMenuGroupId: "navigation",
      keybindings: [monaco.KeyCode.F12],
      run: (ed) => {
        const position = ed.getPosition();
        const line = position ? firstIr(position.lineNumber) : null;
        if (line !== null) onShowInText(line);
      }
    });
    return () => {
      listener.dispose();
      action.dispose();
      collection.clear();
      diff?.dispose();
      if (!diff) editor.dispose();
      model.dispose();
      original?.dispose();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [doc, before, diffing, heat]);

  return (
    <section className="program-view">
      <div className="program-toolbar">
        <div className="flame-title">High-level · {snapshot}</div>
        <div className="program-variants" role="tablist">
          {VARIANTS.map((v) => (
            <button
              key={v.id}
              type="button"
              role="tab"
              aria-selected={v.id === variant}
              className={v.id === variant ? "active" : ""}
              title={v.title}
              onClick={() => setVariant(v.id)}
            >
              {v.label}
            </button>
          ))}
        </div>
        <label className="program-function">
          <span>Function</span>
          <select value={shown} onChange={(event) => setFn(event.currentTarget.value)}>
            <option value={ALL}>All functions</option>
            {functions.map((f) => (
              <option key={f.symbol} value={f.symbol} title={f.symbol}>
                {f.name}
                {profile ? ` · ${percent(functionCycles(profile, f), profile.total)}` : ""}
              </option>
            ))}
          </select>
        </label>
        <label className="program-compare" title={previous ? `Against ${previous.label}` : "The first snapshot has none before it"}>
          <input
            type="checkbox"
            checked={compare}
            disabled={!previous || variant === "changes"}
            onChange={(event) => setCompare(event.currentTarget.checked)}
          />
          <span>vs. previous pass</span>
        </label>
        <span className="flame-hint program-hint">double-click or F12: the line's IR</span>
        <PassStepper step={step} count={snapshots.length} onStep={onStepChange} />
      </div>
      {partial ? <div className="flame-note">{partial}</div> : null}
      {message && !doc ? <div className="flame-message program-message">{message}</div> : null}
      {message && doc ? <div className="flame-note">{message}</div> : null}
      {diffing && before && doc && before.text === doc.text ? (
        <div className="flame-note">This pass did not change {shown ? "this function" : "any function"} at this level.</div>
      ) : null}
      <div className="program-editor" ref={containerRef} key={diffing && before ? "diff" : "plain"} />
    </section>
  );
}

/** A function's cycles: the profile of the snapshot lines its IR spans. */
export function functionCycles(profile: SnapshotProfile, f: ProgramFunction): number {
  return rangeCycles(profile, f.firstLine, f.lastLine);
}

function lineHeat(doc: ProgramDocument, profile: SnapshotProfile): LineHeat[] {
  const own = doc.lines.map((line) => {
    const metrics = line.ir?.length ? sumLines(profile, line.ir) : null;
    return { cycles: metrics?.cycles ?? 0, runs: metrics?.executions ?? 0 };
  });
  // Prefix sums: a scope's cycles are its lines'.
  const prefix = [0];
  for (const o of own) prefix.push(prefix[prefix.length - 1] + o.cycles);
  return doc.lines.map((line, index) => ({
    own: own[index].cycles,
    runs: own[index].runs,
    scope: line.end ? prefix[Math.min(line.end, own.length)] - prefix[index] : null
  }));
}

function heatDecorations(doc: ProgramDocument, heat: LineHeat[], profile: SnapshotProfile) {
  const out: monaco.editor.IModelDeltaDecoration[] = [];
  const texts = doc.text.split("\n");
  const max = heat.reduce((m, h) => Math.max(m, h.own), 0);
  heat.forEach((h, index) => {
    const lineNumber = index + 1;
    const parts: string[] = [];
    const shown = h.scope ?? h.own;
    if (shown > 0 && shown >= profile.total * 0.001) {
      parts.push(`${percent(shown, profile.total)} · ${compact(shown)} cycles`);
    }
    if (h.runs > 0 && h.scope !== null) parts.push(`${compact(h.runs)}×`);
    const level = heatLevel(h.own, max);
    if (level === 0 && parts.length === 0) return;
    const ir = doc.lines[index]?.ir ?? [];
    out.push({
      range: new monaco.Range(lineNumber, 1, lineNumber, (texts[index]?.length ?? 0) + 1),
      options: {
        isWholeLine: true,
        className: level > 0 ? `profile-heat-${level}` : undefined,
        hoverMessage: {
          value: [
            h.scope !== null ? `**${compact(h.scope)} cycles** in this scope (${percent(h.scope, profile.total)} of the run)` : "",
            h.own > 0 ? `${compact(h.own)} cycles on this line` : "",
            ir.length ? `IR line${ir.length > 1 ? "s" : ""} ${ir.slice(0, 6).join(", ")}${ir.length > 6 ? ", …" : ""}` : ""
          ]
            .filter(Boolean)
            .join("  \n")
        },
        after: parts.length > 0 ? { content: `   ${parts.join(" · ")}`, inlineClassName: "profile-after" } : undefined
      }
    });
  });
  return out;
}
