"use client";

import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent as ReactMouseEvent,
  type PointerEvent as ReactPointerEvent,
} from "react";
import {
  addSt2110Channel,
  fetchGraphLayout,
  removeSt2110Channel,
  saveGraphLayout,
  setSt2110OutputDelay,
  setSt2110OutputSource,
  updateSt2110Channel,
  type GraphLayout,
  type St2110Outputs,
  type St2110StatusWithSenders,
} from "@/lib/api";
import { InputDetails, OutputDetails, Panel } from "./NodeDetails";
import { inputStream, signalOf, sourceInput, sourceKind, useSt2110, type Signal } from "./useSt2110";

/**
 * The node as a graph: inputs → generators/processing → outputs, channels
 * and MXL. Wires show what feeds what; dragging from a source's port onto a
 * target rewires it (after a confirmation where it changes what is on air).
 * Nodes can be moved (the layout is kept by the engine for everyone), added
 * from the toolbar and removed from their side panel. Phase 1 of the module
 * graph: drawn from, and edited through, the existing routing API.
 */

type Kind = "input" | "test" | "player" | "tc" | "multiview" | "output" | "channel" | "mxl";

type GNode = {
  id: string;
  kind: Kind;
  col: 0 | 1 | 2;
  title: string;
  sub: string;
  state?: Signal["state"];
  accepts: boolean;
  emits: boolean;
  /** Sender device (output, and the tc/multiview/player feeding it). */
  output?: number;
  /** ST 2110 input number. */
  input?: number;
  channel?: number;
  /** Placed from the toolbar, not on air yet. */
  pending?: boolean;
};

type GEdge = {
  id: string;
  from: string;
  to: string;
  label?: string;
  faint?: boolean;
  dashed?: boolean;
  /** The edge sets this output's source (editable). */
  output?: number;
};

type Pos = { x: number; y: number };
type Choice = { label: string; hint?: string; run: () => Promise<unknown> };
type Pop = { x: number; y: number; title: string; body?: string; choices: Choice[]; delayFor?: number };

const COL_X = [0, 330, 660];
const NODE_W = 230;
const NODE_H = 52;
const GAP = 10;
const GROUP_GAP = 28;
const HEAD = 24;
const GRID = 8;

type MxlStatus = { domain: string | null; inputs: { device: number; grains: number; errors: number }[] } | null;

function mxlOf(status: St2110StatusWithSenders | null): MxlStatus {
  const m = (status as unknown as { mxl?: MxlStatus } | null)?.mxl;
  return m && Array.isArray(m.inputs) ? m : null;
}

function mvFirst(source: string): number {
  return Number(source.split(":")[1] ?? 1) || 1;
}

function sourceLabel(source: string): string {
  const k = sourceKind(source);
  const n = sourceInput(source);
  if (k === "test") return "Test signal";
  if (k === "playback") return "Media player";
  if (k === "multiview") return `Multiviewer RX ${mvFirst(source)}–${mvFirst(source) + 15}`;
  if (k === "tc") return `RX ${n} + timecode`;
  if (k === "channel") return `RX ${n}`;
  return source;
}

function build(status: St2110StatusWithSenders | null, outs: St2110Outputs | null, showAll: boolean, pending: GraphLayout["pending"]) {
  const nodes: GNode[] = [];
  const edges: GEdge[] = [];
  const outputs = outs?.outputs ?? [];
  const channels = outs?.channels ?? [];
  const mxl = mxlOf(status);

  const all = new Set<number>(outs?.inputs ?? []);
  status?.streams.forEach((s) => all.add(s.device));
  const used = new Set<number>();
  status?.streams.forEach((s) => s.kind === "video" && used.add(s.device));
  channels.forEach((c) => c.input != null && used.add(c.input));
  outputs.forEach((o) => {
    const n = sourceInput(o.source);
    if (n != null) used.add(n);
  });
  mxl?.inputs.forEach((i) => used.add(i.device));
  pending?.forEach((p) => p.input != null && used.add(p.input));
  const inputs = [...all].filter((n) => showAll || used.has(n)).sort((a, b) => a - b);
  for (const n of inputs) {
    const stream = inputStream(status, n);
    const sig = signalOf(stream);
    const names = channels.filter((c) => c.input === n && c.name !== `RX ${n}`).map((c) => c.name);
    nodes.push({
      id: `in:${n}`,
      kind: "input",
      col: 0,
      title: `RX ${n}${names.length ? ` · ${names.join(", ")}` : ""}`,
      sub: sig.state === "unrouted" ? "not routed" : `${stream?.format ?? ""} · ${sig.label}`,
      state: sig.state,
      accepts: false,
      emits: true,
      input: n,
    });
  }
  const hasInput = (n: number | null | undefined) => n != null && inputs.includes(n);

  nodes.push({ id: "test", kind: "test", col: 1, title: "Test signal", sub: "bars · tone · ident · time", accepts: false, emits: true });
  const players = outputs.filter((o) => sourceKind(o.source) === "playback");
  nodes.push({
    id: "player",
    kind: "player",
    col: 1,
    title: "Media player",
    sub: players.length ? `playing → ${players.map((o) => `TX ${o.device}`).join(", ")}` : "media library",
    accepts: false,
    emits: true,
  });

  for (const o of outputs) {
    const k = sourceKind(o.source);
    const n = sourceInput(o.source);
    const to = `out:${o.device}`;
    if (k === "tc") {
      const id = `tc:${o.device}`;
      nodes.push({ id, kind: "tc", col: 1, title: "Timecode inserter", sub: `RX ${n} → TX ${o.device}`, accepts: true, emits: true, output: o.device, input: n ?? undefined });
      if (hasInput(n)) edges.push({ id: `e:${id}:in`, from: `in:${n}`, to: id, output: o.device });
      edges.push({ id: `e:${id}:out`, from: id, to, output: o.device });
    } else if (k === "multiview") {
      const first = mvFirst(o.source);
      const id = `mv:${o.device}`;
      nodes.push({ id, kind: "multiview", col: 1, title: "Multiviewer 4×4", sub: `RX ${first}–${first + 15} → TX ${o.device}`, accepts: true, emits: true, output: o.device, input: first });
      for (let i = first; i < first + 16; i++) {
        if (hasInput(i)) edges.push({ id: `e:${id}:${i}`, from: `in:${i}`, to: id, faint: true });
      }
      edges.push({ id: `e:${id}:out`, from: id, to, output: o.device });
    } else if (k === "playback") {
      edges.push({ id: `e:player:${o.device}`, from: "player", to, output: o.device });
    } else if (k === "test") {
      edges.push({ id: `e:test:${o.device}`, from: "test", to, output: o.device });
    } else if (k === "channel" && hasInput(n)) {
      edges.push({ id: `e:in:${n}:${o.device}`, from: `in:${n}`, to, output: o.device, label: o.delay_ms > 0 ? `+${o.delay_ms} ms` : undefined });
    }
  }
  for (const p of pending ?? []) {
    nodes.push({
      id: p.id,
      kind: p.kind,
      col: 1,
      title: p.kind === "tc" ? "Timecode inserter" : "Multiviewer 4×4",
      sub: p.input == null ? "unassigned · wire an input in" : p.kind === "tc" ? `RX ${p.input} → wire to an output` : `RX ${p.input}–${p.input + 15} → wire to an output`,
      accepts: true,
      emits: true,
      pending: true,
      input: p.input,
    });
    if (hasInput(p.input)) edges.push({ id: `e:${p.id}`, from: `in:${p.input}`, to: p.id, dashed: true });
  }

  for (const o of outputs) {
    const video = status?.senders?.find((s) => s.device === o.device && s.kind === "video");
    const state: Signal["state"] = !o.enabled ? "unrouted" : video?.status.running ? "ok" : "none";
    nodes.push({
      id: `out:${o.device}`,
      kind: "output",
      col: 2,
      title: `TX ${o.device}${o.label ? ` · ${o.label}` : ""}`,
      sub: `${o.video_format} · ${sourceLabel(o.source)}${o.enabled ? "" : " · disabled"}`,
      state,
      accepts: true,
      emits: false,
      output: o.device,
    });
  }
  for (const c of channels) {
    const id = `ch:${c.id}`;
    nodes.push({ id, kind: "channel", col: 2, title: c.name, sub: `channel · record + stream${c.input != null ? ` · RX ${c.input}` : ""}`, accepts: true, emits: false, channel: c.id, input: c.input ?? undefined });
    if (hasInput(c.input)) edges.push({ id: `e:${id}`, from: `in:${c.input}`, to: id });
  }
  if (mxl) {
    nodes.push({ id: "mxl", kind: "mxl", col: 2, title: "MXL shared memory", sub: mxl.domain ?? "", state: mxl.inputs.some((i) => i.errors > 0) ? "warn" : "ok", accepts: false, emits: false });
    for (const i of mxl.inputs) {
      if (hasInput(i.device)) edges.push({ id: `e:mxl:${i.device}`, from: `in:${i.device}`, to: "mxl", faint: true });
    }
  }
  return { nodes, edges };
}

const GROUP: Record<Kind, string> = {
  input: "inputs",
  test: "generators",
  player: "generators",
  tc: "processing",
  multiview: "processing",
  output: "outputs",
  channel: "channels",
  mxl: "mxl",
};

/** Default positions: one column per stage, groups separated by a gap. */
function autoLayout(nodes: GNode[]) {
  const pos = new Map<string, Pos>();
  const heads: { x: number; y: number; text: string }[] = [];
  for (const col of [0, 1, 2] as const) {
    let y = 0;
    let last = "";
    for (const n of nodes.filter((m) => m.col === col)) {
      const g = GROUP[n.kind];
      if (g !== last) {
        if (last) y += GROUP_GAP - GAP;
        heads.push({ x: COL_X[col], y, text: g });
        y += HEAD;
        last = g;
      }
      pos.set(n.id, { x: COL_X[col], y });
      y += NODE_H + GAP;
    }
  }
  return { pos, heads };
}

const snap = (v: number) => Math.max(0, Math.round(v / GRID) * GRID);

export default function GraphView() {
  const { status, outputs, refresh } = useSt2110();
  const [showAll, setShowAll] = useState(false);
  const [saved, setSaved] = useState<GraphLayout>({});
  const [pop, setPop] = useState<Pop | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [wireDrag, setWireDrag] = useState<{ from: string; x: number; y: number } | null>(null);
  const [hover, setHover] = useState<string | null>(null);
  const [sel, setSel] = useState<string | null>(null);
  const [moving, setMoving] = useState<{ id: string; x: number; y: number } | null>(null);
  const [adding, setAdding] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  const press = useRef<{ id: string; sx: number; sy: number; ox: number; oy: number; moved: boolean } | null>(null);
  /** When the last drag ended: its trailing click must not close a popover. */
  const dropped = useRef(0);

  useEffect(() => {
    fetchGraphLayout()
      .then(setSaved)
      .catch(() => {});
  }, []);

  const persist = useCallback(async (next: GraphLayout) => {
    setSaved(next);
    try {
      await saveGraphLayout(next);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  const { nodes, edges } = useMemo(() => build(status, outputs, showAll, saved.pending), [status, outputs, showAll, saved.pending]);
  const byId = useMemo(() => new Map(nodes.map((n) => [n.id, n])), [nodes]);
  const auto = useMemo(() => autoLayout(nodes), [nodes]);
  const custom = Object.keys(saved.positions ?? {}).length > 0;
  const posOf = useCallback(
    (id: string): Pos => {
      if (moving?.id === id) return moving;
      return saved.positions?.[id] ?? auto.pos.get(id) ?? { x: 0, y: 0 };
    },
    [moving, saved.positions, auto],
  );
  const { width, height } = useMemo(() => {
    let w = COL_X[2] + NODE_W;
    let h = 0;
    for (const n of nodes) {
      const p = posOf(n.id);
      w = Math.max(w, p.x + NODE_W);
      h = Math.max(h, p.y + NODE_H);
    }
    return { width: w + 40, height: h + 120 };
  }, [nodes, posOf]);

  const local = useCallback((clientX: number, clientY: number) => {
    const r = box.current?.getBoundingClientRect();
    return r ? { x: clientX - r.left, y: clientY - r.top } : { x: clientX, y: clientY };
  }, []);

  const run = async (f: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await f();
      setPop(null);
      refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const setPending = useCallback(
    (id: string, patch: { input?: number } | null) => {
      const list = (saved.pending ?? []).flatMap((p) => (p.id !== id ? [p] : patch ? [{ ...p, ...patch }] : []));
      const positions = { ...(saved.positions ?? {}) };
      if (!patch) delete positions[id];
      return persist({ ...saved, pending: list, positions });
    },
    [saved, persist],
  );

  /** What wiring `from` into `to` would do: a confirmation, an immediate action, or null. */
  const connect = useCallback(
    (from: GNode, to: GNode, at: Pos): Pop | (() => void) | null => {
      const n = from.input;
      const onAir = "This changes what the output sends, on air.";
      if (to.kind === "output" && to.output != null) {
        const d = to.output;
        const set = (source: string) => () => setSt2110OutputSource(d, source);
        const title = `Feed ${to.title}`;
        if (from.kind === "input" && n != null) {
          return {
            ...at,
            title,
            body: onAir,
            choices: [
              { label: `RX ${n} direct`, run: set(`channel:${n}`) },
              { label: `RX ${n} with timecode`, run: set(`tc:${n}`) },
              { label: `Multiviewer RX ${n}–${n + 15}`, run: set(`multiview:${n}`) },
            ],
          };
        }
        if (from.kind === "test") return { ...at, title, body: onAir, choices: [{ label: "Test signal", run: set("test") }] };
        if (from.kind === "player") return { ...at, title, body: `${onAir} Pick the files on the Outputs tab.`, choices: [{ label: "Media player", run: set("playback") }] };
        if ((from.kind === "tc" || from.kind === "multiview") && from.input != null) {
          const source = from.kind === "tc" ? `tc:${from.input}` : `multiview:${from.input}`;
          const pendingId = from.pending ? from.id : null;
          return {
            ...at,
            title,
            body: onAir,
            choices: [
              {
                label: sourceLabel(source),
                run: async () => {
                  await setSt2110OutputSource(d, source);
                  if (pendingId) await setPending(pendingId, null);
                },
              },
            ],
          };
        }
        return null;
      }
      if ((to.kind === "tc" || to.kind === "multiview") && from.kind === "input" && n != null) {
        if (to.pending) return () => void setPending(to.id, { input: n });
        if (to.output == null) return null;
        const d = to.output;
        const source = to.kind === "tc" ? `tc:${n}` : `multiview:${n}`;
        return {
          ...at,
          title: `${to.title} → TX ${d}`,
          body: onAir,
          choices: [{ label: to.kind === "tc" ? `Use RX ${n}` : `Tiles from RX ${n}–${n + 15}`, run: () => setSt2110OutputSource(d, source) }],
        };
      }
      if (to.kind === "channel" && to.channel != null && from.kind === "input" && n != null) {
        const id = to.channel;
        return {
          ...at,
          title: `Move ${to.title} to RX ${n}`,
          body: "The channel's preview, recordings and stream follow the new input.",
          choices: [{ label: `Move to RX ${n}`, run: () => updateSt2110Channel(id, { input: n }) }],
        };
      }
      return null;
    },
    [setPending],
  );

  // Dragging a wire from an output port.
  useEffect(() => {
    if (!wireDrag) return;
    const move = (e: PointerEvent) => {
      const p = local(e.clientX, e.clientY);
      setWireDrag((d) => (d ? { ...d, ...p } : d));
      const el = document.elementFromPoint(e.clientX, e.clientY)?.closest("[data-node]");
      setHover(el?.getAttribute("data-node") ?? null);
    };
    const up = (e: PointerEvent) => {
      const el = document.elementFromPoint(e.clientX, e.clientY)?.closest("[data-node]");
      const to = el ? byId.get(el.getAttribute("data-node") ?? "") : undefined;
      const from = byId.get(wireDrag.from);
      dropped.current = Date.now();
      setWireDrag(null);
      setHover(null);
      if (!from || !to || to.id === from.id) return;
      const r = connect(from, to, local(e.clientX, e.clientY));
      setError(null);
      if (typeof r === "function") r();
      else if (r) setPop(r);
      else setError(`${from.title} cannot feed ${to.title}.`);
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up, { once: true });
    return () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
    };
  }, [wireDrag, byId, connect, local]);

  const startWire = (id: string) => (e: ReactPointerEvent) => {
    e.preventDefault();
    e.stopPropagation();
    setPop(null);
    setWireDrag({ from: id, ...local(e.clientX, e.clientY) });
  };

  // Moving a node: press, drag past a few pixels, release. A press without
  // movement is a click (opens the node's panel).
  const startMove = (id: string) => (e: ReactPointerEvent) => {
    if (e.button !== 0) return;
    const p = posOf(id);
    press.current = { id, sx: e.clientX, sy: e.clientY, ox: p.x, oy: p.y, moved: false };
    const move = (ev: PointerEvent) => {
      const pr = press.current;
      if (!pr) return;
      const dx = ev.clientX - pr.sx;
      const dy = ev.clientY - pr.sy;
      if (!pr.moved && Math.hypot(dx, dy) < 4) return;
      pr.moved = true;
      setMoving({ id: pr.id, x: snap(pr.ox + dx), y: snap(pr.oy + dy) });
    };
    const up = (ev: PointerEvent) => {
      window.removeEventListener("pointermove", move);
      const pr = press.current;
      press.current = null;
      if (!pr) return;
      dropped.current = Date.now();
      if (!pr.moved) {
        setPop(null);
        setSel(pr.id);
        return;
      }
      const at = { x: snap(pr.ox + ev.clientX - pr.sx), y: snap(pr.oy + ev.clientY - pr.sy) };
      setMoving(null);
      // The first move fixes every node where it is now.
      const positions: Record<string, Pos> = {};
      if (!custom) for (const n of nodes) positions[n.id] = auto.pos.get(n.id) ?? { x: 0, y: 0 };
      void persist({ ...saved, positions: { ...positions, ...(saved.positions ?? {}), [pr.id]: at } });
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up, { once: true });
  };

  const addPending = (kind: "tc" | "multiview") => {
    const id = `p:${kind}:${Date.now().toString(36)}`;
    void persist({ ...saved, pending: [...(saved.pending ?? []), { id, kind }] });
    setSel(id);
  };

  const edgeClick = (edge: GEdge) => (e: ReactMouseEvent) => {
    e.stopPropagation();
    const d = edge.output;
    if (d == null) return;
    const o = outputs?.outputs.find((x) => x.device === d);
    if (!o) return;
    setError(null);
    setPop({
      ...local(e.clientX, e.clientY),
      title: `TX ${d}: ${sourceLabel(o.source)}`,
      body: `Startup source: ${sourceLabel(o.configured_source)}.`,
      choices: o.source !== o.configured_source ? [{ label: "Back to the startup source", run: () => setSt2110OutputSource(d, null) }] : [],
      delayFor: sourceKind(o.source) === "channel" ? d : undefined,
    });
  };

  const port = (n: GNode, side: "in" | "out") => {
    const p = posOf(n.id);
    return { x: p.x + (side === "out" ? NODE_W : 0), y: p.y + NODE_H / 2 };
  };

  const wire = (a: Pos, b: Pos) => {
    const dx = Math.max(40, Math.abs(b.x - a.x) / 2);
    return `M ${a.x} ${a.y} C ${a.x + dx} ${a.y}, ${b.x - dx} ${b.y}, ${b.x} ${b.y}`;
  };

  const dragFrom = wireDrag ? byId.get(wireDrag.from) : undefined;
  const target = hover ? byId.get(hover) : undefined;
  const targetOk = !!(dragFrom && target && target.id !== dragFrom.id && connect(dragFrom, target, { x: 0, y: 0 }));
  const selNode = sel ? byId.get(sel) : undefined;

  if (!outputs || !status) return <div className="s2-empty">Loading…</div>;

  return (
    <div
      className="s2-graph-wrap"
      onClick={() => {
        if (Date.now() - dropped.current > 300) setPop(null);
      }}
    >
      <div className="s2-graph-bar">
        <div className="s2-graph-tools">
          <button
            type="button"
            className="s2-btn sm"
            onClick={(e) => {
              e.stopPropagation();
              setAdding((a) => !a);
            }}
          >
            + Channel
          </button>
          <button type="button" className="s2-btn sm" onClick={() => addPending("tc")}>
            + Timecode inserter
          </button>
          <button type="button" className="s2-btn sm" onClick={() => addPending("multiview")}>
            + Multiviewer
          </button>
          <span className="s2-graph-sep" />
          <button type="button" className="s2-btn sm" disabled={!custom} onClick={() => void persist({ ...saved, positions: {} })} title="Back to the column layout">
            Reset layout
          </button>
          <label className="s2-graph-toggle">
            <input type="checkbox" checked={showAll} onChange={(e) => setShowAll(e.target.checked)} /> unused inputs
          </label>
        </div>
        <span className="s2-muted">drag a node to move it · drag from a port to wire · click for details</span>
      </div>
      {adding ? <AddChannel inputs={outputs.inputs ?? []} onDone={() => setAdding(false)} /> : null}
      {error ? <div className="s2-err">{error}</div> : null}
      <div className="s2-graph" ref={box} style={{ width, height }}>
        <svg className="s2-graph-wires" width={width} height={height}>
          {edges.map((e) => {
            const a = byId.get(e.from);
            const b = byId.get(e.to);
            if (!a || !b) return null;
            const pa = port(a, "out");
            const pb = port(b, "in");
            const d = wire(pa, pb);
            const cls = ["s2-wire"];
            if (e.faint) cls.push("faint");
            if (e.dashed) cls.push("dashed");
            if (e.output != null) cls.push("editable");
            if (sel && (e.from === sel || e.to === sel)) cls.push("hl");
            return (
              <g key={e.id} className={cls.join(" ")}>
                <path d={d} className="s2-wire-line" />
                {e.output != null ? <path d={d} className="s2-wire-hit" onClick={edgeClick(e)} /> : null}
                {e.label ? (
                  <text x={(pa.x + pb.x) / 2} y={(pa.y + pb.y) / 2 - 6} className="s2-wire-label" textAnchor="middle">
                    {e.label}
                  </text>
                ) : null}
              </g>
            );
          })}
          {wireDrag && dragFrom ? <path d={wire(port(dragFrom, "out"), wireDrag)} className={`s2-wire-drag${targetOk ? " ok" : ""}`} /> : null}
        </svg>
        {!custom
          ? auto.heads.map((h) => (
              <div key={`${h.x}:${h.y}`} className="s2-graph-head" style={{ left: h.x, top: h.y }}>
                {h.text}
              </div>
            ))
          : null}
        {nodes.map((n) => {
          const p = posOf(n.id);
          const cls = ["s2-gnode", n.kind];
          if (n.pending) cls.push("pending");
          if (wireDrag && hover === n.id) cls.push(targetOk ? "drop-ok" : "drop-no");
          if (sel === n.id) cls.push("selected");
          if (moving?.id === n.id) cls.push("moving");
          return (
            <div
              key={n.id}
              data-node={n.id}
              className={cls.join(" ")}
              style={{ left: p.x, top: p.y, width: NODE_W, height: NODE_H }}
              onPointerDown={startMove(n.id)}
            >
              {n.accepts ? <span className="s2-port in" /> : null}
              <div className="s2-gnode-title">
                {n.state ? <span className={`s2-dot ${n.state === "unrouted" ? "" : n.state}`} /> : null}
                <span title={n.title}>{n.title}</span>
              </div>
              <div className="s2-gnode-sub" title={n.sub}>
                {n.sub}
              </div>
              {n.emits ? <span className="s2-port out" title="Drag to wire" onPointerDown={startWire(n.id)} /> : null}
            </div>
          );
        })}
        {pop ? (
          <div className="s2-graph-pop" style={{ left: Math.min(pop.x, width - 260), top: pop.y }} onClick={(e) => e.stopPropagation()}>
            <div className="s2-graph-pop-title">{pop.title}</div>
            {pop.body ? <div className="s2-muted s2-graph-pop-body">{pop.body}</div> : null}
            {pop.choices.map((c) => (
              <button key={c.label} type="button" className="s2-btn sm s2-graph-choice" disabled={busy} onClick={() => run(c.run)} title={c.hint}>
                {c.label}
              </button>
            ))}
            {pop.delayFor != null ? <DelayEdit device={pop.delayFor} busy={busy} run={run} /> : null}
            <button type="button" className="s2-btn sm s2-graph-cancel" onClick={() => setPop(null)}>
              Cancel
            </button>
          </div>
        ) : null}
      </div>
      {selNode ? (
        <NodePanel
          key={selNode.id}
          node={selNode}
          outputs={outputs}
          onClose={() => setSel(null)}
          onRemovePending={() => {
            void setPending(selNode.id, null).then(() => setSel(null));
          }}
        />
      ) : null}
    </div>
  );
}

function NodePanel({
  node,
  outputs,
  onClose,
  onRemovePending,
}: {
  node: GNode;
  outputs: St2110Outputs;
  onClose: () => void;
  onRemovePending: () => void;
}) {
  if (node.kind === "input" && node.input != null) {
    return (
      <Panel title={`RX ${node.input}`} onClose={onClose}>
        <InputDetails device={node.input} />
      </Panel>
    );
  }
  if (node.kind === "output" && node.output != null) {
    return (
      <Panel title={node.title} onClose={onClose}>
        <OutputDetails device={node.output} />
      </Panel>
    );
  }
  if (node.kind === "channel" && node.channel != null) {
    return (
      <Panel title={node.title} onClose={onClose}>
        <ChannelPanel id={node.channel} name={node.title} input={node.input} onRemoved={onClose} />
      </Panel>
    );
  }
  if (node.pending) {
    return (
      <Panel title={node.title} onClose={onClose}>
        <p className="s2-muted s2-gpanel-note">
          Not on air. Wire an input into it{node.kind === "multiview" ? " (the first of its 16 tiles)" : ""}, then wire it to an output.
        </p>
        <Confirm
          label="Remove"
          question="Remove this node?"
          run={async () => {
            onRemovePending();
          }}
        />
      </Panel>
    );
  }
  if ((node.kind === "tc" || node.kind === "multiview") && node.output != null) {
    const o = outputs.outputs.find((x) => x.device === node.output);
    return (
      <Panel title={node.title} onClose={onClose}>
        <p className="s2-muted s2-gpanel-note">{node.sub}</p>
        {o ? (
          <Confirm
            label="Remove"
            question={`TX ${o.device} goes back to its startup source: ${sourceLabel(o.configured_source)}.`}
            run={() => setSt2110OutputSource(o.device, null)}
            onDone={onClose}
          />
        ) : null}
      </Panel>
    );
  }
  const text: Partial<Record<Kind, string>> = {
    test: "Colour bars, tone, ident and time. Wire it to an output to send it.",
    player: "Plays files from the media library. Wire it to an output, then pick the files on the Outputs tab.",
    mxl: "Inputs published as MXL flows in shared memory (st2110.mxl in the config).",
  };
  return (
    <Panel title={node.title} onClose={onClose}>
      <p className="s2-muted s2-gpanel-note">{text[node.kind] ?? node.sub}</p>
    </Panel>
  );
}

function ChannelPanel({ id, name, input, onRemoved }: { id: number; name: string; input?: number; onRemoved: () => void }) {
  const { refresh } = useSt2110();
  const [value, setValue] = useState(name);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const rename = async () => {
    setBusy(true);
    setError(null);
    try {
      await updateSt2110Channel(id, { name: value.trim() });
      refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <>
      <p className="s2-muted s2-gpanel-note">
        Preview, recording and streaming of {input != null ? `RX ${input}` : "no input"}. Wire another input into it to move it.
      </p>
      <section className="s2-gsec">
        <h4>Name</h4>
        <div className="s2-gactions start">
          <input className="s2-ginput wide" value={value} onChange={(e) => setValue(e.target.value)} />
          <button type="button" className="s2-btn sm" disabled={busy || !value.trim() || value.trim() === name} onClick={rename}>
            Rename
          </button>
        </div>
        {error ? <div className="s2-err">{error}</div> : null}
      </section>
      <section className="s2-gsec">
        <Confirm label="Delete channel" question="Stops its preview, recordings and stream, and removes it." run={() => removeSt2110Channel(id)} onDone={onRemoved} />
      </section>
    </>
  );
}

/** A destructive action behind a second click. */
function Confirm({ label, question, run, onDone }: { label: string; question: string; run: () => Promise<unknown>; onDone?: () => void }) {
  const { refresh } = useSt2110();
  const [ask, setAsk] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const go = async () => {
    setBusy(true);
    setError(null);
    try {
      await run();
      refresh();
      onDone?.();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="s2-gconfirm">
      {ask ? (
        <>
          <span className="s2-muted">{question}</span>
          <div className="s2-gactions">
            <button type="button" className="s2-btn sm danger" disabled={busy} onClick={go}>
              {label}
            </button>
            <button type="button" className="s2-btn sm" disabled={busy} onClick={() => setAsk(false)}>
              Back
            </button>
          </div>
        </>
      ) : (
        <button type="button" className="s2-btn sm danger" onClick={() => setAsk(true)}>
          {label}…
        </button>
      )}
      {error ? <div className="s2-err">{error}</div> : null}
    </div>
  );
}

function AddChannel({ inputs, onDone }: { inputs: number[]; onDone: () => void }) {
  const { refresh } = useSt2110();
  const [name, setName] = useState("");
  const [input, setInput] = useState<number | "">(inputs[0] ?? "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const create = async () => {
    if (input === "") return;
    setBusy(true);
    setError(null);
    try {
      await addSt2110Channel(name.trim(), input);
      refresh();
      onDone();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="s2-graph-add" onClick={(e) => e.stopPropagation()}>
      <span className="s2-muted">new channel</span>
      <input className="s2-ginput wide" placeholder="Name" value={name} autoFocus onChange={(e) => setName(e.target.value)} />
      <select className="s2-ginput" value={input} onChange={(e) => setInput(e.target.value === "" ? "" : Number(e.target.value))}>
        {inputs.map((n) => (
          <option key={n} value={n}>
            RX {n}
          </option>
        ))}
      </select>
      <button type="button" className="s2-btn sm primary" disabled={busy || !name.trim() || input === ""} onClick={create}>
        Create
      </button>
      <button type="button" className="s2-btn sm" onClick={onDone}>
        Cancel
      </button>
      {error ? <span className="s2-err">{error}</span> : null}
    </div>
  );
}

function DelayEdit({ device, busy, run }: { device: number; busy: boolean; run: (f: () => Promise<unknown>) => Promise<void> }) {
  const { outputs } = useSt2110();
  const current = outputs?.outputs.find((o) => o.device === device)?.delay_ms ?? 0;
  const [ms, setMs] = useState(String(current));
  return (
    <div className="s2-graph-delay">
      <label>
        delay <input type="number" min={0} max={10000} step={20} value={ms} onChange={(e) => setMs(e.target.value)} /> ms
      </label>
      <button type="button" className="s2-btn sm" disabled={busy || Number(ms) === current} onClick={() => run(() => setSt2110OutputDelay(device, Number(ms) || 0))}>
        Set
      </button>
    </div>
  );
}
