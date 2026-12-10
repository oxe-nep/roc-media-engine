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
  setSt2110OutputDelay,
  setSt2110OutputSource,
  updateSt2110Channel,
  type St2110Outputs,
  type St2110StatusWithSenders,
} from "@/lib/api";
import NodeDetails from "./NodeDetails";
import { inputStream, signalOf, sourceInput, sourceKind, useSt2110, type Signal } from "./useSt2110";

/**
 * The node as a graph: inputs → processing → outputs, recording channels and
 * MXL. Wires show what feeds what; dragging from a source's port onto a target
 * rewires it (after a confirmation, since outputs are on air). Phase 1 of the
 * module graph: it is drawn from, and edits through, the existing routing API.
 */

type Kind = "input" | "test" | "player" | "tc" | "multiview" | "output" | "channel" | "mxl";

type GNode = {
  id: string;
  kind: Kind;
  col: 0 | 1 | 2;
  title: string;
  sub: string;
  state?: Signal["state"];
  /** Has an input port (something can be wired into it). */
  accepts: boolean;
  /** Has an output port (it can feed something). */
  emits: boolean;
  /** Sender device (output, and the tc/multiview/player feeding it). */
  output?: number;
  /** ST 2110 input number. */
  input?: number;
  channel?: number;
};

type GEdge = {
  id: string;
  from: string;
  to: string;
  label?: string;
  /** Drawn thin: one of many (multiviewer tiles, MXL). */
  faint?: boolean;
  /** The edge sets this output's source (editable). */
  output?: number;
};

type Choice = { label: string; hint?: string; run: () => Promise<unknown> };
type Pop = { x: number; y: number; title: string; body?: string; choices: Choice[]; delayFor?: number };

const COL_X = [0, 330, 660];
const NODE_W = 230;
const NODE_H = 52;
const GAP = 10;
const GROUP_GAP = 28;
const HEAD = 24;

type MxlStatus = { domain: string | null; inputs: { device: number; grains: number; errors: number }[] } | null;

function mxlOf(status: St2110StatusWithSenders | null): MxlStatus {
  const m = (status as unknown as { mxl?: MxlStatus } | null)?.mxl;
  return m && Array.isArray(m.inputs) ? m : null;
}

function sourceLabel(source: string): string {
  const k = sourceKind(source);
  const n = sourceInput(source);
  if (k === "test") return "Test signal";
  if (k === "playback") return "Media player";
  if (k === "multiview") {
    const first = Number(source.split(":")[1] ?? 1) || 1;
    return `Multiviewer RX ${first}–${first + 15}`;
  }
  if (k === "tc") return `RX ${n} + timecode`;
  if (k === "channel") return `RX ${n}`;
  return source;
}

function build(status: St2110StatusWithSenders | null, outs: St2110Outputs | null, showAll: boolean) {
  const nodes: GNode[] = [];
  const edges: GEdge[] = [];
  const outputs = outs?.outputs ?? [];
  const channels = outs?.channels ?? [];
  const mxl = mxlOf(status);

  // Inputs: every receiver, or only the ones in use.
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
  const inputs = [...all].filter((n) => showAll || used.has(n)).sort((a, b) => a - b);
  for (const n of inputs) {
    const sig = signalOf(inputStream(status, n));
    const names = channels.filter((c) => c.input === n).map((c) => c.name);
    const fmt = inputStream(status, n)?.format;
    nodes.push({
      id: `in:${n}`,
      kind: "input",
      col: 0,
      title: `RX ${n}${names.length ? ` · ${names.join(", ")}` : ""}`,
      sub: sig.state === "unrouted" ? "Not routed" : `${fmt ?? ""} · ${sig.label}`,
      state: sig.state,
      accepts: false,
      emits: true,
      input: n,
    });
  }
  const hasInput = (n: number | null) => n != null && inputs.includes(n);

  // Processing: the generators are always there, so they can be wired.
  nodes.push({ id: "test", kind: "test", col: 1, title: "Test signal", sub: "Bars, tone, ident and time", accepts: false, emits: true });
  const players = outputs.filter((o) => sourceKind(o.source) === "playback");
  nodes.push({
    id: "player",
    kind: "player",
    col: 1,
    title: "Media player",
    sub: players.length ? `Playing to ${players.map((o) => `TX ${o.device}`).join(", ")}` : "Files from the media library",
    accepts: false,
    emits: true,
  });

  for (const o of outputs) {
    const k = sourceKind(o.source);
    const n = sourceInput(o.source);
    const to = `out:${o.device}`;
    if (k === "tc") {
      const id = `tc:${o.device}`;
      nodes.push({ id, kind: "tc", col: 1, title: "Timecode inserter", sub: `RX ${n} → TX ${o.device}`, accepts: true, emits: true, output: o.device });
      if (hasInput(n)) edges.push({ id: `e:${id}:in`, from: `in:${n}`, to: id, output: o.device });
      edges.push({ id: `e:${id}:out`, from: id, to, output: o.device });
    } else if (k === "multiview") {
      const first = Number(o.source.split(":")[1] ?? 1) || 1;
      const id = `mv:${o.device}`;
      nodes.push({ id, kind: "multiview", col: 1, title: "Multiviewer 4×4", sub: `RX ${first}–${first + 15} → TX ${o.device}`, accepts: true, emits: true, output: o.device });
      for (let i = first; i < first + 16; i++) {
        if (hasInput(i)) edges.push({ id: `e:${id}:${i}`, from: `in:${i}`, to: id, faint: true });
      }
      edges.push({ id: `e:${id}:out`, from: id, to, output: o.device });
    } else if (k === "playback") {
      edges.push({ id: `e:player:${o.device}`, from: "player", to, output: o.device });
    } else if (k === "test") {
      edges.push({ id: `e:test:${o.device}`, from: "test", to, output: o.device });
    } else if (k === "channel" && hasInput(n)) {
      edges.push({
        id: `e:in:${n}:${o.device}`,
        from: `in:${n}`,
        to,
        output: o.device,
        label: o.delay_ms > 0 ? `delay ${o.delay_ms} ms` : undefined,
      });
    }
  }

  // Sinks: outputs, then recording/streaming channels, then MXL.
  for (const o of outputs) {
    const video = status?.senders?.find((s) => s.device === o.device && s.kind === "video");
    const running = video?.status.running ?? false;
    const state: Signal["state"] = !o.enabled ? "unrouted" : running ? "ok" : "none";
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
    nodes.push({ id, kind: "channel", col: 2, title: c.name, sub: "Channel: record and stream", accepts: true, emits: false, channel: c.id, input: c.input ?? undefined });
    if (hasInput(c.input)) edges.push({ id: `e:${id}`, from: `in:${c.input}`, to: id });
  }
  if (mxl) {
    nodes.push({
      id: "mxl",
      kind: "mxl",
      col: 2,
      title: "MXL shared memory",
      sub: mxl.domain ?? "",
      state: mxl.inputs.some((i) => i.errors > 0) ? "warn" : "ok",
      accepts: false,
      emits: false,
    });
    for (const i of mxl.inputs) {
      if (hasInput(i.device)) edges.push({ id: `e:mxl:${i.device}`, from: `in:${i.device}`, to: "mxl", faint: true });
    }
  }
  return { nodes, edges };
}

/** Positions: one column per stage, groups of a kind separated by a gap. */
function layout(nodes: GNode[]) {
  const pos = new Map<string, { x: number; y: number }>();
  const heads: { x: number; y: number; text: string }[] = [];
  const groupName: Record<Kind, string> = {
    input: "Inputs",
    test: "Generators",
    player: "Generators",
    tc: "Processing",
    multiview: "Processing",
    output: "Outputs",
    channel: "Channels",
    mxl: "MXL",
  };
  let height = 0;
  for (const col of [0, 1, 2] as const) {
    let y = 0;
    let last = "";
    for (const n of nodes.filter((m) => m.col === col)) {
      const g = groupName[n.kind];
      if (g !== last) {
        if (last) y += GROUP_GAP - GAP;
        heads.push({ x: COL_X[col], y, text: g });
        y += HEAD;
        last = g;
      }
      pos.set(n.id, { x: COL_X[col], y });
      y += NODE_H + GAP;
    }
    height = Math.max(height, y);
  }
  return { pos, heads, height, width: COL_X[2] + NODE_W };
}

export default function GraphView() {
  const { status, outputs, refresh } = useSt2110();
  const [showAll, setShowAll] = useState(false);
  const [pop, setPop] = useState<Pop | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [drag, setDrag] = useState<{ from: string; x: number; y: number } | null>(null);
  const [hover, setHover] = useState<string | null>(null);
  const [sel, setSel] = useState<{ kind: "input" | "output"; device: number } | null>(null);
  const box = useRef<HTMLDivElement>(null);
  /** When the last drag ended: its trailing click must not close the popover. */
  const dropped = useRef(0);

  const { nodes, edges } = useMemo(() => build(status, outputs, showAll), [status, outputs, showAll]);
  const { pos, heads, height, width } = useMemo(() => layout(nodes), [nodes]);
  const byId = useMemo(() => new Map(nodes.map((n) => [n.id, n])), [nodes]);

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

  /** What wiring `from` into `to` would do; null if it cannot. */
  const connect = useCallback(
    (from: GNode, to: GNode, at: { x: number; y: number }): Pop | null => {
      const n = from.input;
      if (to.kind === "output" && to.output != null) {
        const d = to.output;
        const set = (source: string) => () => setSt2110OutputSource(d, source);
        const title = `Feed ${to.title}`;
        const body = "This changes what the output sends, on air.";
        if (from.kind === "input" && n != null) {
          return {
            ...at,
            title,
            body,
            choices: [
              { label: `RX ${n} direct`, run: set(`channel:${n}`) },
              { label: `RX ${n} with timecode`, hint: "Through a timecode inserter", run: set(`tc:${n}`) },
              { label: `Multiviewer RX ${n}–${n + 15}`, hint: "4×4 mosaic starting at this input", run: set(`multiview:${n}`) },
            ],
          };
        }
        if (from.kind === "test") return { ...at, title, body, choices: [{ label: "Test signal", run: set("test") }] };
        if (from.kind === "player") {
          return { ...at, title, body: `${body} Pick the files on the Outputs tab.`, choices: [{ label: "Media player", run: set("playback") }] };
        }
        if ((from.kind === "tc" || from.kind === "multiview") && from.output != null) {
          const src = outputs?.outputs.find((o) => o.device === from.output)?.source;
          if (src) return { ...at, title, body, choices: [{ label: `Same as TX ${from.output}: ${sourceLabel(src)}`, run: set(src) }] };
        }
        return null;
      }
      if ((to.kind === "tc" || to.kind === "multiview") && to.output != null && from.kind === "input" && n != null) {
        const d = to.output;
        const source = to.kind === "tc" ? `tc:${n}` : `multiview:${n}`;
        return {
          ...at,
          title: `${to.title} → TX ${d}`,
          body: "This changes what the output sends, on air.",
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
    [outputs],
  );

  // Dragging a wire from an output port.
  useEffect(() => {
    if (!drag) return;
    const move = (e: PointerEvent) => {
      const p = local(e.clientX, e.clientY);
      setDrag((d) => (d ? { ...d, ...p } : d));
      const el = document.elementFromPoint(e.clientX, e.clientY)?.closest("[data-node]");
      setHover(el?.getAttribute("data-node") ?? null);
    };
    const up = (e: PointerEvent) => {
      const el = document.elementFromPoint(e.clientX, e.clientY)?.closest("[data-node]");
      const to = el ? byId.get(el.getAttribute("data-node") ?? "") : undefined;
      const from = byId.get(drag.from);
      dropped.current = Date.now();
      setDrag(null);
      setHover(null);
      if (!from || !to || to.id === from.id) return;
      const p = connect(from, to, local(e.clientX, e.clientY));
      setError(null);
      if (p) setPop(p);
      else setError(`${from.title} cannot feed ${to.title}.`);
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up, { once: true });
    return () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
    };
  }, [drag, byId, connect, local]);

  const startDrag = (id: string) => (e: ReactPointerEvent) => {
    e.preventDefault();
    e.stopPropagation();
    setPop(null);
    setDrag({ from: id, ...local(e.clientX, e.clientY) });
  };

  const edgeClick = (edge: GEdge) => (e: ReactMouseEvent) => {
    e.stopPropagation();
    const d = edge.output;
    if (d == null) return;
    const o = outputs?.outputs.find((x) => x.device === d);
    if (!o) return;
    const direct = sourceKind(o.source) === "channel";
    setError(null);
    setPop({
      ...local(e.clientX, e.clientY),
      title: `TX ${d}: ${sourceLabel(o.source)}`,
      body: `Startup source: ${sourceLabel(o.configured_source)}.`,
      choices: o.source !== o.configured_source ? [{ label: "Back to the startup source", run: () => setSt2110OutputSource(d, null) }] : [],
      delayFor: direct ? d : undefined,
    });
  };

  const port = (n: GNode, side: "in" | "out") => {
    const p = pos.get(n.id)!;
    return { x: p.x + (side === "out" ? NODE_W : 0), y: p.y + NODE_H / 2 };
  };

  const wire = (a: { x: number; y: number }, b: { x: number; y: number }) => {
    const dx = Math.max(40, (b.x - a.x) / 2);
    return `M ${a.x} ${a.y} C ${a.x + dx} ${a.y}, ${b.x - dx} ${b.y}, ${b.x} ${b.y}`;
  };

  const dragFrom = drag ? byId.get(drag.from) : undefined;
  const target = hover ? byId.get(hover) : undefined;
  const targetOk = !!(dragFrom && target && target.id !== dragFrom.id && connect(dragFrom, target, { x: 0, y: 0 }));

  if (!outputs || !status) return <div className="s2-empty">Loading…</div>;

  return (
    <div
      className="s2-graph-wrap"
      onClick={() => {
        if (Date.now() - dropped.current > 300) setPop(null);
      }}
    >
      <div className="s2-graph-bar">
        <span className="s2-muted">Drag from a port on the right of a source onto what it should feed. Click a wire for its options, an input or output for its SDP and addresses.</span>
        <label className="s2-graph-toggle">
          <input type="checkbox" checked={showAll} onChange={(e) => setShowAll(e.target.checked)} /> Show unused inputs
        </label>
      </div>
      {error ? <div className="s2-err">{error}</div> : null}
      <div className="s2-graph" ref={box} style={{ width, height }}>
        <svg className="s2-graph-wires" width={width} height={height}>
          {edges.map((e) => {
            const a = byId.get(e.from);
            const b = byId.get(e.to);
            if (!a || !b || !pos.has(a.id) || !pos.has(b.id)) return null;
            const pa = port(a, "out");
            const pb = port(b, "in");
            const d = wire(pa, pb);
            return (
              <g key={e.id} className={`s2-wire${e.faint ? " faint" : ""}${e.output != null ? " editable" : ""}`}>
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
          {drag && dragFrom ? <path d={wire(port(dragFrom, "out"), { x: drag.x, y: drag.y })} className={`s2-wire-drag${targetOk ? " ok" : ""}`} /> : null}
        </svg>
        {heads.map((h) => (
          <div key={`${h.x}:${h.y}`} className="s2-graph-head" style={{ left: h.x, top: h.y }}>
            {h.text}
          </div>
        ))}
        {nodes.map((n) => {
          const p = pos.get(n.id)!;
          const cls = ["s2-gnode", n.kind];
          if (drag && hover === n.id) cls.push(targetOk ? "drop-ok" : "drop-no");
          const detail =
            n.kind === "input" && n.input != null
              ? { kind: "input" as const, device: n.input }
              : n.kind === "output" && n.output != null
                ? { kind: "output" as const, device: n.output }
                : null;
          if (detail) cls.push("clickable");
          if (detail && sel?.kind === detail.kind && sel.device === detail.device) cls.push("selected");
          return (
            <div
              key={n.id}
              data-node={n.id}
              className={cls.join(" ")}
              style={{ left: p.x, top: p.y, width: NODE_W, height: NODE_H }}
              onClick={
                detail
                  ? (e) => {
                      e.stopPropagation();
                      setPop(null);
                      setSel(detail);
                    }
                  : undefined
              }
            >
              {n.accepts ? <span className="s2-port in" /> : null}
              <div className="s2-gnode-title">
                {n.state ? <span className={`s2-dot ${n.state === "unrouted" ? "" : n.state}`} /> : null}
                <span title={n.title}>{n.title}</span>
              </div>
              <div className="s2-gnode-sub" title={n.sub}>
                {n.sub}
              </div>
              {n.emits ? <span className="s2-port out" title="Drag to connect" onPointerDown={startDrag(n.id)} /> : null}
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
      {sel ? <NodeDetails key={`${sel.kind}:${sel.device}`} kind={sel.kind} device={sel.device} onClose={() => setSel(null)} /> : null}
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
        Delay{" "}
        <input type="number" min={0} max={10000} step={20} value={ms} onChange={(e) => setMs(e.target.value)} /> ms
      </label>
      <button type="button" className="s2-btn sm" disabled={busy || Number(ms) === current} onClick={() => run(() => setSt2110OutputDelay(device, Number(ms) || 0))}>
        Set
      </button>
    </div>
  );
}
