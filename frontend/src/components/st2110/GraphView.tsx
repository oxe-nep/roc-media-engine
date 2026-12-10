"use client";

import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent as ReactMouseEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";
import {
  addModule,
  addSt2110Channel,
  fetchGraphLayout,
  fetchModules,
  fetchMxlFlows,
  fetchPlayoutMedia,
  removeModule,
  sendModulePlayerCmd,
  updateModule,
  removeSt2110Channel,
  saveGraphLayout,
  setSt2110OutputDelay,
  setSt2110OutputSource,
  updateSt2110Channel,
  type GraphLayout,
  type ModuleInfo,
  type Modules,
  type MxlFlowInfo,
  type MxlSendLane,
  type PlayoutMediaItem,
  type St2110Outputs,
  type St2110StatusWithSenders,
} from "@/lib/api";
import MvEditor from "./MvEditor";
import { InputDetails, OutputDetails, Panel } from "./NodeDetails";
import { PlaybackControls } from "./OutputsView";
import {
  FIXED_FORMATS,
  inputStream,
  mvBlock,
  mvDescribe,
  mvInputs,
  mvResize,
  mvSource,
  parseMv,
  signalOf,
  sourceInput,
  sourceKind,
  sourceModule,
  useSt2110,
  type MvSpec,
  type Signal,
} from "./useSt2110";

/**
 * The node as a graph: inputs → generators/processing → outputs, channels
 * and MXL. Wires show what feeds what; dragging from a source's port onto a
 * target rewires it (after a confirmation where it changes what is on air).
 * Nodes can be moved (the layout is kept by the engine for everyone; a node
 * dropped on another moves to the nearest free spot), added from the toolbar
 * or the right-click menu, and removed from their panel or menu. Phase 1 of
 * the module graph: drawn from, and edited through, the existing routing API.
 * Modules (MXL sources so far) are real engine objects: added from the flow
 * browser, wired to an output like any source.
 */

type Kind = "input" | "module" | "test" | "player" | "tc" | "multiview" | "output" | "channel" | "mxl";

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
  /** Engine module id. */
  module?: string;
  /** Placed from the toolbar, not on air yet. */
  pending?: boolean;
  /** Multiviewer layout (null: pending one not set up yet). */
  mv?: MvSpec | null;
  /** A converter module: its config (a wire in sets its source). */
  conv?: Record<string, unknown>;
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

/** What an `mxl-publish` module publishes: `in:N` or `out:N`. */
function published(m: ModuleInfo): { role: "in" | "out"; device: number } | null {
  if (m.kind !== "mxl-publish") return null;
  const r = /^(in|out):(\d+)$/.exec(String(m.config.stream ?? "").trim());
  return r ? { role: r[1] as "in" | "out", device: Number(r[2]) } : null;
}

/** The stream an `mxl-send` module sends, as a title: `TX 1`. */
function sentName(m: ModuleInfo): string {
  const r = /^(in|out):(\d+)$/.exec(String(m.config.stream ?? "").trim());
  return r ? `${r[1] === "in" ? "RX" : "TX"} ${r[2]}` : String(m.config.stream ?? "?");
}

/** A module as a node title: an MXL source by its flow's label. */
function moduleTitle(m: ModuleInfo): string {
  const p = published(m);
  if (p) return `MXL publish · ${p.role === "in" ? "RX" : "TX"} ${p.device}`;
  if (m.kind === "mxl-send") return `MXL send · ${sentName(m)} → ${String(m.config.receiver ?? "?").replace(/:\d+$/, "")}`;
  if (m.kind === "test-signal") return `Test signal ${m.id}`;
  if (m.kind === "converter") return `Converter ${m.id} → ${String(m.config.format ?? "?")}`;
  if (m.kind === "player") return `Media player ${m.id}`;
  if (m.kind === "mxl-source") {
    const label = m.status.video_label ?? m.status.audio_label;
    return label ? `MXL · ${label.replace(/ (video|audio)$/i, "")}` : `MXL source ${m.id}`;
  }
  return `${m.kind} ${m.id}`;
}

function sourceLabel(source: string, mods?: ModuleInfo[]): string {
  const k = sourceKind(source);
  const n = sourceInput(source);
  if (k === "module") {
    const id = sourceModule(source);
    const m = mods?.find((x) => x.id === id);
    return m ? moduleTitle(m) : `Module ${id}`;
  }
  if (k === "test") return "Test signal";
  if (k === "playback") return "Media player";
  if (k === "multiview") {
    const m = parseMv(source);
    return m ? `Multiviewer ${mvDescribe(m)}` : "Multiviewer";
  }
  if (k === "tc") return `RX ${n} + timecode`;
  if (k === "channel") return `RX ${n}`;
  return source;
}

function build(
  status: St2110StatusWithSenders | null,
  outs: St2110Outputs | null,
  showAll: boolean,
  pending: GraphLayout["pending"],
  mods: ModuleInfo[],
) {
  const nodes: GNode[] = [];
  const edges: GEdge[] = [];
  const outputs = outs?.outputs ?? [];
  const channels = outs?.channels ?? [];
  const publishers = mods.filter((m) => m.kind === "mxl-publish");
  const senders = mods.filter((m) => m.kind === "mxl-send");
  const sources = mods.filter((m) => m.kind !== "mxl-publish" && m.kind !== "mxl-send");

  const all = new Set<number>(outs?.inputs ?? []);
  status?.streams.forEach((s) => all.add(s.device));
  const used = new Set<number>();
  status?.streams.forEach((s) => s.kind === "video" && used.add(s.device));
  channels.forEach((c) => c.input != null && used.add(c.input));
  outputs.forEach((o) => {
    const n = sourceInput(o.source);
    if (n != null) used.add(n);
    const m = parseMv(o.source);
    if (m) mvInputs(m).forEach((i) => used.add(i));
  });
  publishers.forEach((m) => {
    const p = published(m);
    if (p?.role === "in") used.add(p.device);
  });
  pending?.forEach((p) => {
    if (p.input != null) used.add(p.input);
    const m = p.source ? parseMv(p.source) : null;
    if (m) mvInputs(m).forEach((i) => used.add(i));
  });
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

  for (const m of sources) {
    const st = m.status;
    const running = st.state === "running";
    const fmt = m.video_format ?? st.video_format;
    const what =
      m.kind === "test-signal"
        ? [st.pattern, fmt, st.tone].filter(Boolean).join(" · ")
        : m.kind === "player"
          ? [st.playback, st.current, fmt].filter(Boolean).join(" · ")
          : m.kind === "converter"
            ? [st.input_format ? `${st.input_format} → ${fmt}` : null, st.plan].filter(Boolean).join(" · ")
            : [fmt, st.audio_channels ? `${st.audio_channels} ch` : null].filter(Boolean).join(" · ");
    const conv = m.kind === "converter";
    nodes.push({
      id: `mod:${m.id}`,
      kind: "module",
      col: m.kind === "mxl-source" ? 0 : 1,
      title: moduleTitle(m),
      sub: running ? what || "running" : (st.last_error ?? st.state ?? "starting"),
      state: running ? "ok" : "warn",
      accepts: conv,
      emits: true,
      module: m.id,
      conv: conv ? m.config : undefined,
    });
  }
  // Converters' sources (after all module nodes exist).
  for (const m of sources.filter((x) => x.kind === "converter")) {
    const src = String(m.config.source ?? "");
    const r = /^in:(\d+)$/.exec(src);
    if (r && hasInput(Number(r[1]))) edges.push({ id: `e:conv:${m.id}`, from: `in:${r[1]}`, to: `mod:${m.id}` });
    const mm = /^module:(.+)$/.exec(src);
    if (mm && sources.some((x) => x.id === mm[1])) edges.push({ id: `e:conv:${m.id}`, from: `mod:${mm[1]}`, to: `mod:${m.id}` });
  }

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
      const m = parseMv(o.source) ?? mvBlock(1);
      const id = `mv:${o.device}`;
      nodes.push({
        id,
        kind: "multiview",
        col: 1,
        title: `Multiviewer ${m.cols}×${m.rows}`,
        sub: `${mvDescribe(m).split(" · ")[1]} → TX ${o.device}`,
        accepts: true,
        emits: true,
        output: o.device,
        mv: m,
      });
      for (const i of mvInputs(m)) {
        if (hasInput(i)) edges.push({ id: `e:${id}:${i}`, from: `in:${i}`, to: id, faint: i !== m.audio });
      }
      edges.push({ id: `e:${id}:out`, from: id, to, output: o.device });
    } else if (k === "playback") {
      edges.push({ id: `e:player:${o.device}`, from: "player", to, output: o.device });
    } else if (k === "test") {
      edges.push({ id: `e:test:${o.device}`, from: "test", to, output: o.device });
    } else if (k === "module") {
      const id = sourceModule(o.source);
      if (id && mods.some((m) => m.id === id)) edges.push({ id: `e:mod:${id}:${o.device}`, from: `mod:${id}`, to, output: o.device });
    } else if (k === "channel" && hasInput(n)) {
      edges.push({ id: `e:in:${n}:${o.device}`, from: `in:${n}`, to, output: o.device, label: o.delay_ms > 0 ? `+${o.delay_ms} ms` : undefined });
    }
  }
  for (const p of pending ?? []) {
    if (p.kind === "multiview") {
      const m = p.source ? parseMv(p.source) : null;
      const ins = m ? mvInputs(m) : [];
      nodes.push({
        id: p.id,
        kind: "multiview",
        col: 1,
        title: `Multiviewer ${m ? `${m.cols}×${m.rows}` : ""}`.trim(),
        sub: ins.length ? `${mvDescribe(m!).split(" · ")[1]} → wire to an output` : "empty · wire inputs in",
        accepts: true,
        emits: true,
        pending: true,
        mv: m,
      });
      for (const i of ins) if (hasInput(i)) edges.push({ id: `e:${p.id}:${i}`, from: `in:${i}`, to: p.id, dashed: true });
      continue;
    }
    nodes.push({
      id: p.id,
      kind: p.kind,
      col: 1,
      title: "Timecode inserter",
      sub: p.input == null ? "unassigned · wire an input in" : `RX ${p.input} → wire to an output`,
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
      sub: `${o.video_format} · ${sourceLabel(o.source, mods)}${o.enabled ? "" : " · disabled"}`,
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
  for (const m of publishers) {
    const p = published(m);
    const st = m.status;
    const running = st.state === "running" && !st.last_error;
    nodes.push({
      id: `mod:${m.id}`,
      kind: "mxl",
      col: 2,
      title: moduleTitle(m),
      sub: st.state !== "running" ? (st.state ?? "starting") : st.video_format ? `${st.video_format} · ${st.grains ?? 0} grains` : "waiting for media",
      state: running ? "ok" : "warn",
      accepts: false,
      emits: false,
      module: m.id,
    });
    if (p?.role === "in" && hasInput(p.device)) edges.push({ id: `e:mod:${m.id}`, from: `in:${p.device}`, to: `mod:${m.id}`, faint: true });
    if (p?.role === "out" && outputs.some((x) => x.device === p.device)) edges.push({ id: `e:mod:${m.id}`, from: `out:${p.device}`, to: `mod:${m.id}`, faint: true });
  }
  for (const m of senders) {
    const st = m.status;
    const v = st.video;
    nodes.push({
      id: `mod:${m.id}`,
      kind: "mxl",
      col: 2,
      title: moduleTitle(m),
      sub: st.state === "sending" ? `sending · ${v ? `${v.transfers} grains` : `${st.audio?.samples ?? 0} samples`}` : (st.state ?? "starting"),
      state: st.state === "sending" ? "ok" : "warn",
      accepts: false,
      emits: false,
      module: m.id,
    });
    const from = publishers.find((x) => String(x.config.stream ?? "").trim() === String(m.config.stream ?? "").trim());
    if (from) edges.push({ id: `e:mod:${m.id}`, from: `mod:${from.id}`, to: `mod:${m.id}`, faint: true });
  }
  return { nodes, edges };
}

const GROUP: Record<Kind, string> = {
  input: "inputs",
  module: "modules",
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

/** `m` with input `n` in its first empty tile, the grid grown (to 4×4) if full; null if no room or already shown. */
function mvAdd(m: MvSpec, n: number): MvSpec | null {
  if (m.tiles.includes(n)) return null;
  let cur = m;
  while (!cur.tiles.includes(0)) {
    if (cur.cols >= 4 && cur.rows >= 4) return null;
    const side = Math.min(4, Math.max(cur.cols, cur.rows) + 1);
    cur = mvResize(cur, side, side);
  }
  const tiles = [...cur.tiles];
  tiles[tiles.indexOf(0)] = n;
  return { ...cur, tiles, audio: cur.audio || n };
}

const snap = (v: number) => Math.max(0, Math.round(v / GRID) * GRID);

/** `at`, or the nearest grid spot (straight down, up, right, left) where a node clears every node in `others`. */
function freeSpot(at: Pos, others: Pos[]): Pos {
  const hit = (p: Pos) => others.some((o) => Math.abs(o.x - p.x) < NODE_W + GAP / 2 && Math.abs(o.y - p.y) < NODE_H + GAP / 2);
  if (!hit(at)) return at;
  for (let d = GRID; d < 4000; d += GRID) {
    for (const c of [
      { x: at.x, y: at.y + d },
      { x: at.x, y: at.y - d },
      { x: at.x + d, y: at.y },
      { x: at.x - d, y: at.y },
    ]) {
      if (c.x >= 0 && c.y >= 0 && !hit(c)) return c;
    }
  }
  return at;
}

type MenuItem = { label: string; icon?: string; danger?: boolean; run: () => void } | "sep";
type Menu = { x: number; y: number; node?: string };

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
  /** The add-channel form: closed, open, or open for one input. */
  const [adding, setAdding] = useState<boolean | number>(false);
  const [menu, setMenu] = useState<Menu | null>(null);
  /** The MXL flow browser: closed, open, or open to place the new node at a spot. */
  const [browse, setBrowse] = useState<Pos | true | null>(null);
  const [mods, setMods] = useState<Modules | null>(null);
  const box = useRef<HTMLDivElement>(null);
  const press = useRef<{ id: string; sx: number; sy: number; ox: number; oy: number; moved: boolean } | null>(null);
  /** When the last drag ended: its trailing click must not close a popover. */
  const dropped = useRef(0);

  useEffect(() => {
    fetchGraphLayout()
      .then(setSaved)
      .catch(() => {});
  }, []);

  // Modules carry live counters: poll them (an engine without them: none).
  const reloadMods = useCallback(() => {
    fetchModules()
      .then(setMods)
      .catch(() => setMods(null));
  }, []);
  useEffect(() => {
    reloadMods();
    const t = setInterval(reloadMods, 3000);
    return () => clearInterval(t);
  }, [reloadMods]);
  const modList = useMemo(() => mods?.modules ?? [], [mods]);
  const canMxl = !!mods?.kinds.some((k) => k.kind === "mxl-source");
  const canPublish = !!mods?.kinds.some((k) => k.kind === "mxl-publish");
  const canTest = !!mods?.kinds.some((k) => k.kind === "test-signal");
  const canConvert = !!mods?.kinds.some((k) => k.kind === "converter");
  const canPlayer = !!mods?.kinds.some((k) => k.kind === "player");
  /** The module publishing `in:N` / `out:N`, if any. */
  const publisherOf = (stream: string) => modList.find((m) => m.kind === "mxl-publish" && String(m.config.stream ?? "").trim() === stream);
  const publish = (stream: string) => async () => {
    setError(null);
    try {
      await addModule("mxl-publish", { stream });
      reloadMods();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const persist = useCallback(async (next: GraphLayout) => {
    setSaved(next);
    try {
      await saveGraphLayout(next);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  const { nodes, edges } = useMemo(() => build(status, outputs, showAll, saved.pending, modList), [status, outputs, showAll, saved.pending, modList]);
  const byId = useMemo(() => new Map(nodes.map((n) => [n.id, n])), [nodes]);
  const auto = useMemo(() => autoLayout(nodes), [nodes]);
  const custom = Object.keys(saved.positions ?? {}).length > 0;
  // Where every node is: saved spots first, then the rest (new nodes) at
  // their column spot or the nearest free one, so nothing lands on top.
  const placed = useMemo(() => {
    const m = new Map<string, Pos>();
    const auto0 = (id: string) => auto.pos.get(id) ?? { x: 0, y: 0 };
    if (!custom) {
      for (const n of nodes) m.set(n.id, auto0(n.id));
      return m;
    }
    for (const n of nodes) {
      const p = saved.positions?.[n.id];
      if (p) m.set(n.id, p);
    }
    for (const n of nodes) {
      if (!m.has(n.id)) m.set(n.id, freeSpot(auto0(n.id), [...m.values()]));
    }
    return m;
  }, [nodes, custom, saved.positions, auto]);
  const posOf = useCallback(
    (id: string): Pos => (moving?.id === id ? moving : (placed.get(id) ?? { x: 0, y: 0 })),
    [moving, placed],
  );
  /** Every node's spot fixed as it is now, plus `id` at `at` (moved off any node it would cover). */
  const withSpot = useCallback(
    (id: string, at: Pos): Record<string, Pos> => {
      const others = [...placed.entries()].filter(([k]) => k !== id).map(([, p]) => p);
      return { ...(saved.positions ?? {}), ...Object.fromEntries(placed), [id]: freeSpot({ x: snap(at.x), y: snap(at.y) }, others) };
    },
    [placed, saved.positions],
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
    (id: string, patch: { input?: number; source?: string } | null) => {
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
        if (from.kind === "module" && from.module) {
          return { ...at, title, body: `${onAir} The output takes the module's video format.`, choices: [{ label: from.title, run: set(`module:${from.module}`) }] };
        }
        if (from.kind === "player") return { ...at, title, body: `${onAir} Pick the files on the Outputs tab.`, choices: [{ label: "Media player", run: set("playback") }] };
        if (from.kind === "tc" || from.kind === "multiview") {
          const source =
            from.kind === "tc" ? (from.input != null ? `tc:${from.input}` : null) : from.mv && mvInputs(from.mv).length ? mvSource(from.mv) : null;
          if (!source) return null;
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
      if (to.kind === "module" && to.module && to.conv) {
        const id = to.module;
        const cfg = to.conv;
        const source = from.kind === "input" && n != null ? `in:${n}` : from.kind === "module" && from.module && from.module !== id ? `module:${from.module}` : null;
        if (!source) return null;
        return {
          ...at,
          title: `Convert ${from.title}`,
          body: "Outputs playing the converter switch to the new source.",
          choices: [{ label: `Convert ${from.title} to ${String(cfg.format ?? "")}`, run: () => updateModule(id, { ...cfg, source }) }],
        };
      }
      if (to.kind === "multiview" && from.kind === "input" && n != null) {
        const cur = to.mv ?? { cols: 2, rows: 2, tiles: [0, 0, 0, 0], audio: 0 };
        if (to.pending) {
          const next = mvAdd(cur, n);
          return next ? () => void setPending(to.id, { source: mvSource(next) }) : null;
        }
        if (to.output == null) return null;
        const d = to.output;
        const set = (m: MvSpec) => () => setSt2110OutputSource(d, mvSource(m));
        const choices: Choice[] = [];
        const added = cur.tiles.includes(n) ? null : mvAdd(cur, n);
        if (added) {
          const grew = added.cols !== cur.cols || added.rows !== cur.rows;
          choices.push({ label: grew ? `Add RX ${n} (grid → ${added.cols}×${added.rows})` : `Add RX ${n} to tile ${added.tiles.indexOf(n) + 1}`, run: set(added) });
        }
        if (cur.tiles.includes(n) && cur.audio !== n) choices.push({ label: `Sound from RX ${n}`, run: set({ ...cur, audio: n }) });
        choices.push({ label: `4×4 from RX ${n} (RX ${n}–${n + 15})`, run: set(mvBlock(n)) });
        return { ...at, title: `${to.title} → TX ${d}`, body: `${onAir} Tiles one by one: click the node.`, choices };
      }
      if (to.kind === "tc" && from.kind === "input" && n != null) {
        if (to.pending) return () => void setPending(to.id, { input: n });
        if (to.output == null) return null;
        const d = to.output;
        return { ...at, title: `${to.title} → TX ${d}`, body: onAir, choices: [{ label: `Use RX ${n}`, run: () => setSt2110OutputSource(d, `tc:${n}`) }] };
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
      setMoving(null);
      // Fixes every node where it is now (the first move leaves the column
      // layout); dropped on a node, it moves to the nearest free spot.
      void persist({ ...saved, positions: withSpot(pr.id, { x: pr.ox + ev.clientX - pr.sx, y: pr.oy + ev.clientY - pr.sy }) });
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up, { once: true });
  };

  /** Place a new timecode inserter or multiviewer (at `at`, else in its column). */
  const addPending = (kind: "tc" | "multiview", at?: Pos) => {
    const id = `p:${kind}:${Date.now().toString(36)}`;
    const pending = [...(saved.pending ?? []), { id, kind }];
    void persist({ ...saved, pending, positions: at ? withSpot(id, at) : saved.positions });
    setSel(id);
  };

  /** Add a test signal or media player in the outputs' most common format (at `at`, else in its column). */
  /** A converter from `source`: interlaced sources to progressive, others to 1080i50. */
  const addConverter = async (source: string, at?: Pos) => {
    setError(null);
    const r = /^in:(\d+)$/.exec(source);
    const fmt = r ? (inputStream(status, Number(r[1]))?.format ?? "") : (modList.find((m) => `module:${m.id}` === source)?.video_format ?? "");
    const format = /^1080i/.test(fmt) ? "1080p50" : "1080i50";
    try {
      const { id } = await addModule("converter", { source, format });
      reloadMods();
      if (at) void persist({ ...saved, positions: withSpot(`mod:${id}`, at) });
      setSel(`mod:${id}`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const addGenerator = async (kind: "test-signal" | "player", at?: Pos) => {
    setError(null);
    const count = new Map<string, number>();
    for (const o of outputs?.outputs ?? []) if (FIXED_FORMATS.includes(o.video_format)) count.set(o.video_format, (count.get(o.video_format) ?? 0) + 1);
    const format = [...count.entries()].sort((a, b) => b[1] - a[1])[0]?.[0] ?? "1080i50";
    try {
      const { id } = await addModule(kind, { format });
      reloadMods();
      if (at) void persist({ ...saved, positions: withSpot(`mod:${id}`, at) });
      setSel(`mod:${id}`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  useEffect(() => {
    if (!menu) return;
    const key = (e: KeyboardEvent) => e.key === "Escape" && setMenu(null);
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, [menu]);

  /** Right-click menu: on the canvas, what can be added; on a node, what can be done to it. */
  const menuItems = (m: Menu): MenuItem[] => {
    const at = { x: m.x, y: m.y };
    const n = m.node ? byId.get(m.node) : undefined;
    if (!n) {
      const items: MenuItem[] = [
        { label: "Add multiviewer", icon: "fa-table-cells", run: () => addPending("multiview", at) },
        { label: "Add timecode inserter", icon: "fa-clock", run: () => addPending("tc", at) },
        ...(canTest ? [{ label: "Add test signal", icon: "fa-tv", run: () => void addGenerator("test-signal", at) }] : []),
        ...(canPlayer ? [{ label: "Add media player", icon: "fa-film", run: () => void addGenerator("player", at) }] : []),
        ...(canMxl ? [{ label: "Add MXL source…", icon: "fa-right-to-bracket", run: () => setBrowse(at) }] : []),
        { label: "Add channel…", icon: "fa-plus", run: () => setAdding(true) },
        "sep",
        { label: showAll ? "Hide unused inputs" : "Show unused inputs", run: () => setShowAll((v) => !v) },
      ];
      if (custom) items.push({ label: "Reset layout", run: () => void persist({ ...saved, positions: {} }) });
      return items;
    }
    const ask = (title: string, body: string, label: string, f: () => Promise<unknown>) => () => {
      dropped.current = Date.now();
      setPop({ ...at, title, body, choices: [{ label, run: f }] });
    };
    const items: MenuItem[] = [{ label: n.kind === "multiview" ? "Configure…" : "Details…", icon: "fa-sliders", run: () => setSel(n.id) }];
    const o = n.output != null ? outputs?.outputs.find((x) => x.device === n.output) : undefined;
    if (n.kind === "input" && n.input != null) {
      const k = n.input;
      items.push({ label: `New channel on RX ${k}…`, icon: "fa-plus", run: () => setAdding(k) });
      if (canPublish && !publisherOf(`in:${k}`)) items.push({ label: "Publish to MXL", icon: "fa-share-nodes", run: () => void publish(`in:${k}`)() });
      if (canConvert) items.push({ label: "Convert…", icon: "fa-right-left", run: () => void addConverter(`in:${k}`, { x: at.x + 40, y: at.y }) });
    }
    if (n.kind === "module" && n.module && canConvert) {
      const src = `module:${n.module}`;
      items.push({ label: "Convert…", icon: "fa-right-left", run: () => void addConverter(src, { x: at.x + 40, y: at.y }) });
    }
    if (n.kind === "output" && n.output != null && !n.pending && canPublish && !publisherOf(`out:${n.output}`)) {
      items.push({ label: "Publish to MXL", icon: "fa-share-nodes", run: () => void publish(`out:${n.output}`)() });
    }
    if ((n.kind === "module" || n.kind === "mxl") && n.module) {
      const id = n.module;
      items.push("sep", {
        label: "Remove…",
        danger: true,
        run: ask(`Remove ${n.title}`, removeText(modList.find((x) => x.id === id)), "Remove", async () => {
          await removeModule(id);
          reloadMods();
          setSel((s) => (s === n.id ? null : s));
        }),
      });
    }
    if (n.kind === "channel" && n.channel != null) {
      const id = n.channel;
      items.push("sep", {
        label: "Delete channel…",
        danger: true,
        run: ask(`Delete ${n.title}`, "Stops its preview, recordings and stream, and removes it.", "Delete channel", async () => {
          await removeSt2110Channel(id);
          setSel((s) => (s === n.id ? null : s));
        }),
      });
    }
    if (n.pending) {
      items.push("sep", {
        label: "Remove",
        danger: true,
        run: () => {
          void setPending(n.id, null);
          setSel((s) => (s === n.id ? null : s));
        },
      });
    } else if ((n.kind === "tc" || n.kind === "multiview") && o && o.source !== o.configured_source) {
      items.push("sep", {
        label: "Remove…",
        danger: true,
        run: ask(`Remove ${n.title}`, `TX ${o.device} goes back to its startup source: ${sourceLabel(o.configured_source)}.`, "Remove", () =>
          setSt2110OutputSource(o.device, null),
        ),
      });
    } else if (n.kind === "output" && o && o.source !== o.configured_source) {
      items.push("sep", {
        label: "Back to startup source…",
        run: ask(`TX ${o.device}`, `Back to ${sourceLabel(o.configured_source)}, on air.`, "Back to the startup source", () => setSt2110OutputSource(o.device, null)),
      });
    }
    return items;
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
      title: `TX ${d}: ${sourceLabel(o.source, modList)}`,
      body: `Startup source: ${sourceLabel(o.configured_source, modList)}.`,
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
        setMenu(null);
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
              setAdding((a) => (a === false ? true : false));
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
          {canTest ? (
            <button type="button" className="s2-btn sm" onClick={() => void addGenerator("test-signal")}>
              + Test signal
            </button>
          ) : null}
          {canPlayer ? (
            <button type="button" className="s2-btn sm" onClick={() => void addGenerator("player")}>
              + Media player
            </button>
          ) : null}
          {canMxl ? (
            <button
              type="button"
              className="s2-btn sm"
              onClick={(e) => {
                e.stopPropagation();
                setBrowse((b) => (b ? null : true));
              }}
            >
              + MXL source
            </button>
          ) : null}
          <span className="s2-graph-sep" />
          <button type="button" className="s2-btn sm" disabled={!custom} onClick={() => void persist({ ...saved, positions: {} })} title="Back to the column layout">
            Reset layout
          </button>
          <label className="s2-graph-toggle">
            <input type="checkbox" checked={showAll} onChange={(e) => setShowAll(e.target.checked)} /> unused inputs
          </label>
        </div>
        <span className="s2-muted">drag to move · drag from a port to wire · click for details · right-click to add or remove</span>
      </div>
      {adding !== false ? (
        <AddChannel
          key={String(adding)}
          inputs={outputs.inputs ?? []}
          initial={typeof adding === "number" ? adding : undefined}
          onDone={() => setAdding(false)}
        />
      ) : null}
      {browse ? (
        <MxlBrowser
          onClose={() => setBrowse(null)}
          onCreate={(id) => {
            const at = browse;
            setBrowse(null);
            reloadMods();
            if (at && at !== true) void persist({ ...saved, positions: withSpot(`mod:${id}`, at) });
            setSel(`mod:${id}`);
          }}
        />
      ) : null}
      {error ? <div className="s2-err">{error}</div> : null}
      <div
        className="s2-graph"
        ref={box}
        style={{ width, height }}
        onContextMenu={(e) => {
          e.preventDefault();
          const el = (e.target as HTMLElement).closest("[data-node]");
          setPop(null);
          setMenu({ ...local(e.clientX, e.clientY), node: el?.getAttribute("data-node") ?? undefined });
        }}
      >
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
        {menu ? (
          <div
            className="s2-menu"
            style={{ left: Math.min(menu.x, width - 230), top: menu.y }}
            onClick={(e) => e.stopPropagation()}
            onPointerDown={(e) => e.stopPropagation()}
            onContextMenu={(e) => {
              e.preventDefault();
              e.stopPropagation();
            }}
          >
            {menu.node ? <div className="s2-menu-head">{byId.get(menu.node)?.title}</div> : null}
            {menuItems(menu).map((it, i) =>
              it === "sep" ? (
                <div key={i} className="s2-menu-sep" />
              ) : (
                <button
                  key={i}
                  type="button"
                  className={`s2-menu-item${it.danger ? " danger" : ""}`}
                  onClick={() => {
                    setMenu(null);
                    it.run();
                  }}
                >
                  <i className={`fa-solid ${it.icon ?? "fa-fw"} fa-fw`} aria-hidden />
                  {it.label}
                </button>
              ),
            )}
          </div>
        ) : null}
      </div>
      {selNode ? (
        <NodePanel
          key={selNode.id}
          node={selNode}
          outputs={outputs}
          mods={modList}
          canSend={!!mods?.kinds.some((k) => k.kind === "mxl-send")}
          onClose={() => setSel(null)}
          onPending={(patch) => setPending(selNode.id, patch)}
          onModules={reloadMods}
        />
      ) : null}
    </div>
  );
}

function NodePanel({
  node,
  outputs,
  mods,
  canSend,
  onClose,
  onPending,
  onModules,
}: {
  node: GNode;
  outputs: St2110Outputs;
  mods: ModuleInfo[];
  /** This build has the `mxl-send` module. */
  canSend: boolean;
  onClose: () => void;
  /** Change (or with null, remove) a node that is not on air yet. */
  onPending: (patch: { source?: string } | null) => Promise<void>;
  /** Modules changed: reload them. */
  onModules: () => void;
}) {
  const { refresh } = useSt2110();
  if (node.kind === "mxl" && node.module) {
    const m = mods.find((x) => x.id === node.module);
    return (
      <Panel title={node.title} onClose={onClose}>
        {!m ? (
          <p className="s2-muted s2-gpanel-note">Module {node.module} is gone.</p>
        ) : m.kind === "mxl-send" ? (
          <SendDetails m={m} onSaved={onModules} />
        ) : (
          <PublishDetails m={m} canSend={canSend} onAdded={onModules} />
        )}
        <section className="s2-gsec">
          <Confirm
            label="Remove"
            question={m?.kind === "mxl-send" ? "Stops sending to the other host and removes the module." : "Stops publishing to MXL and removes the module."}
            run={() => removeModule(node.module!)}
            onDone={() => {
              onModules();
              onClose();
            }}
          />
        </section>
      </Panel>
    );
  }
  if (node.kind === "module" && node.module) {
    const m = mods.find((x) => x.id === node.module);
    const users = outputs.outputs.filter((o) => o.source === `module:${node.module}`).map((o) => `TX ${o.device}`);
    return (
      <Panel title={node.title} onClose={onClose}>
        {m ? <ModuleDetails m={m} users={users} onSaved={onModules} /> : <p className="s2-muted s2-gpanel-note">Module {node.module} is gone.</p>}
        <section className="s2-gsec">
          {users.length ? (
            <p className="s2-muted s2-gpanel-note">{users.join(", ")} plays this module: give it another source to remove the module.</p>
          ) : (
            <Confirm
              label="Remove"
              question={removeText(m)}
              run={() => removeModule(node.module!)}
              onDone={() => {
                onModules();
                onClose();
              }}
            />
          )}
        </section>
      </Panel>
    );
  }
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
  if (node.kind === "multiview") {
    const names = new Map<number, string>();
    for (const c of outputs.channels) if (c.input != null && !names.has(c.input)) names.set(c.input, c.name);
    const o = node.output != null ? outputs.outputs.find((x) => x.device === node.output) : undefined;
    return (
      <Panel title={node.title || "Multiviewer"} onClose={onClose}>
        <p className="s2-muted s2-gpanel-note">
          {node.pending
            ? "Not on air. Set it up here or wire inputs into it, then wire it to an output."
            : `On air on TX ${node.output}. Labels and REC tally come from the channels.`}
        </p>
        <MvEditor
          key={node.mv ? mvSource(node.mv) : "new"}
          spec={node.mv ?? null}
          inputs={outputs.inputs ?? []}
          names={names}
          onAir={node.pending ? undefined : `TX ${node.output} changes on air.`}
          applyLabel={node.pending ? "Save" : "Apply"}
          onApply={async (s) => {
            if (node.pending) await onPending({ source: mvSource(s) });
            else if (node.output != null) {
              await setSt2110OutputSource(node.output, mvSource(s));
              refresh();
            }
          }}
        />
        <section className="s2-gsec">
          {node.pending ? (
            <Confirm label="Remove" question="Remove this multiviewer?" run={() => onPending(null)} />
          ) : o && o.source !== o.configured_source ? (
            <Confirm
              label="Remove"
              question={`TX ${o.device} goes back to its startup source: ${sourceLabel(o.configured_source, mods)}.`}
              run={() => setSt2110OutputSource(o.device, null)}
              onDone={onClose}
            />
          ) : (
            <p className="s2-muted s2-gpanel-note">The startup source of TX {o?.device}: give the output another source to take it off.</p>
          )}
        </section>
      </Panel>
    );
  }
  if (node.pending) {
    return (
      <Panel title={node.title} onClose={onClose}>
        <p className="s2-muted s2-gpanel-note">Not on air. Wire an input into it, then wire it to an output.</p>
        <Confirm label="Remove" question="Remove this node?" run={() => onPending(null)} />
      </Panel>
    );
  }
  if (node.kind === "tc" && node.output != null) {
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

/** What a module reads and how it is doing. */
function removeText(m: ModuleInfo | undefined): string {
  switch (m?.kind) {
    case "mxl-publish":
      return "Stops publishing; its flows stay in the domain until the next start.";
    case "mxl-source":
      return "Stops reading its flows and removes it.";
    case "mxl-send":
      return "Stops sending to the other host; the flows there stay until its receiver drops them.";
    default:
      return "Stops it and removes it.";
  }
}

function ModuleDetails({ m, users, onSaved }: { m: ModuleInfo; users: string[]; onSaved: () => void }) {
  if (m.kind === "test-signal") return <TestSignalDetails m={m} users={users} onSaved={onSaved} />;
  if (m.kind === "converter") return <ConverterDetails m={m} users={users} onSaved={onSaved} />;
  if (m.kind === "player") return <PlayerDetails m={m} users={users} onSaved={onSaved} />;
  return <MxlSourceDetails m={m} users={users} />;
}

const PATTERNS: [string, string][] = [
  ["smpte100", "SMPTE bars 100%"],
  ["smpte75", "SMPTE bars 75%"],
  ["smpte", "SMPTE bars (classic)"],
  ["bar", "Moving bar"],
  ["colors", "Colour spectrum"],
  ["gradient", "Grey ramp"],
  ["zone-plate", "Zone plate"],
  ["chroma-zone-plate", "Chroma zone plate"],
  ["checkers-1", "Checkers 1 px"],
  ["checkers-8", "Checkers 8 px"],
  ["circular", "Circular"],
  ["pinwheel", "Pinwheel"],
  ["spokes", "Spokes"],
  ["ball", "Moving ball"],
  ["snow", "Snow"],
  ["black", "Black"],
  ["white", "White"],
  ["red", "Red"],
  ["green", "Green"],
  ["blue", "Blue"],
  ["solid-color", "Solid colour…"],
];

/** Format select, shared by the generators. Changing it changes the format of outputs playing the module. */
function FormatField({ value, onChange }: { value: string; onChange: (v: string) => void }) {
  return (
    <label className="s2-field">
      Format
      <select value={value} onChange={(e) => onChange(e.target.value)}>
        {FIXED_FORMATS.map((f) => (
          <option key={f} value={f}>
            {f}
          </option>
        ))}
      </select>
    </label>
  );
}

function onAirNote(users: string[]): string {
  return users.length ? ` On air on ${users.join(", ")}; a format change switches ${users.length > 1 ? "them" : "it"} too.` : "";
}

function TestSignalDetails({ m, users, onSaved }: { m: ModuleInfo; users: string[]; onSaved: () => void }) {
  const st = m.status;
  const c = m.config as Record<string, unknown>;
  const init = useMemo(
    () => ({
      format: String(c.format ?? "1080i50"),
      pattern: String(c.pattern ?? "smpte100"),
      color: String(c.color ?? "#808080"),
      // The effective overlays (the status has them even for the short form).
      overlays: ((c.overlays ?? st.overlays ?? []) as Partial<Ov>[]).map(normOv),
      tone: c.tone !== false,
      tone_hz: Number(c.tone_hz ?? 1000),
      tone_dbfs: Number(c.tone_dbfs ?? -18),
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [JSON.stringify(c), JSON.stringify(st.overlays ?? null)],
  );
  const [f, setF] = useState(init);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => setF(init), [init]);
  const set = <K extends keyof typeof f>(k: K, v: (typeof f)[K]) => setF((x) => ({ ...x, [k]: v }));
  const dirty = JSON.stringify(f) !== JSON.stringify(init);
  const save = async () => {
    setBusy(true);
    setError(null);
    try {
      await updateModule(m.id, {
        format: f.format,
        pattern: f.pattern,
        ...(f.pattern === "solid-color" ? { color: f.color } : {}),
        overlays: f.overlays,
        tone: f.tone,
        tone_hz: f.tone_hz,
        tone_dbfs: f.tone_dbfs,
      });
      onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <>
      <p className="s2-muted s2-gpanel-note">
        A test pattern with text and a tone. Wire it to outputs to send it; they take its format.{onAirNote(users)}
      </p>
      <section className="s2-gsec s2-gform">
        <h4>Picture</h4>
        <FormatField value={f.format} onChange={(v) => set("format", v)} />
        <label className="s2-field">
          Pattern
          <select value={f.pattern} onChange={(e) => set("pattern", e.target.value)}>
            {PATTERNS.map(([v, l]) => (
              <option key={v} value={v}>
                {l}
              </option>
            ))}
          </select>
        </label>
        {f.pattern === "solid-color" ? (
          <label className="s2-field">
            Colour
            <input type="color" value={f.color} onChange={(e) => set("color", e.target.value)} />
          </label>
        ) : null}
        <OverlayEditor list={f.overlays} onChange={(v) => set("overlays", v)} />
      </section>
      <section className="s2-gsec s2-gform">
        <h4>Sound</h4>
        <label className="s2-check">
          <input type="checkbox" checked={f.tone} onChange={(e) => set("tone", e.target.checked)} /> Tone on all 8 channels
        </label>
        {f.tone ? (
          <div className="s2-row">
            <label className="s2-field">
              Hz
              <input type="number" min={20} max={20000} step={1} value={f.tone_hz} onChange={(e) => set("tone_hz", Number(e.target.value))} />
            </label>
            <label className="s2-field">
              dBFS
              <input type="number" min={-60} max={0} step={1} value={f.tone_dbfs} onChange={(e) => set("tone_dbfs", Number(e.target.value))} />
            </label>
          </div>
        ) : null}
      </section>
      <section className="s2-gsec">
        <div className="s2-row">
          <button type="button" className="s2-btn primary" disabled={!dirty || busy} onClick={() => void save()}>
            {busy ? "Applying…" : "Apply"}
          </button>
          {dirty ? (
            <button type="button" className="s2-btn" disabled={busy} onClick={() => setF(init)}>
              Undo
            </button>
          ) : null}
        </div>
        {error ? <div className="s2-err">{error}</div> : null}
      </section>
      <section className="s2-gsec">
        <h4>Status</h4>
        <div className="s2-kv">
          <span>state</span>
          <span>{st.state}</span>
        </div>
        <div className="s2-kv">
          <span>format</span>
          <span>{st.video_format}</span>
        </div>
        <div className="s2-kv">
          <span>frames</span>
          <span>{st.frames ?? 0}</span>
        </div>
        {st.tone ? (
          <div className="s2-kv">
            <span>tone</span>
            <span>
              {st.tone} · {st.audio_chunks ?? 0} chunks
            </span>
          </div>
        ) : null}
      </section>
    </>
  );
}

type Ov = {
  type: "text" | "clock" | "counter";
  text: string;
  format: string;
  mode: "time" | "frames";
  size: number;
  x: number;
  y: number;
  color: string;
  font: string;
  bold: boolean;
  box: number;
  outline: boolean;
};

const OV_DEFAULT: Record<Ov["type"], Partial<Ov>> = {
  text: { text: "TEXT", size: 4.5, x: 50, y: 50, font: "Sans" },
  clock: { format: "%Y-%m-%d %H:%M:%S", size: 3.5, x: 5, y: 94, font: "Monospace" },
  counter: { mode: "time", size: 3.5, x: 95, y: 94, font: "Monospace" },
};

function normOv(o: Partial<Ov>): Ov {
  const type = o.type ?? "text";
  const d = OV_DEFAULT[type];
  return {
    type,
    text: o.text ?? d.text ?? "",
    format: o.format ?? d.format ?? "%Y-%m-%d %H:%M:%S",
    mode: o.mode ?? "time",
    size: o.size ?? d.size ?? 4.5,
    x: o.x ?? d.x ?? 50,
    y: o.y ?? d.y ?? 50,
    color: o.color ?? "#ffffff",
    font: o.font ?? d.font ?? "Sans",
    bold: o.bold ?? true,
    box: o.box ?? 30,
    outline: o.outline ?? true,
  };
}

/** Where an overlay sits: nine title-safe spots, else "custom". */
const SPOTS: [string, number, number][] = [
  ["Top left", 5, 6],
  ["Top", 50, 6],
  ["Top right", 95, 6],
  ["Left", 5, 50],
  ["Centre", 50, 50],
  ["Right", 95, 50],
  ["Bottom left", 5, 94],
  ["Bottom", 50, 94],
  ["Bottom right", 95, 94],
];

/** The test signal's texts, clocks and counters: what, where, how big, how it looks. */
function OverlayEditor({ list, onChange }: { list: Ov[]; onChange: (v: Ov[]) => void }) {
  const put = (i: number, patch: Partial<Ov>) => onChange(list.map((o, k) => (k === i ? { ...o, ...patch } : o)));
  const move = (i: number, d: number) => {
    const j = i + d;
    if (j < 0 || j >= list.length) return;
    const n = [...list];
    [n[i], n[j]] = [n[j], n[i]];
    onChange(n);
  };
  const add = (type: Ov["type"]) => onChange([...list, normOv({ type })]);
  return (
    <div className="s2-ovs">
      <h4>Overlays</h4>
      {list.map((o, i) => {
        const spot = SPOTS.find(([, x, y]) => x === o.x && y === o.y)?.[0] ?? "";
        return (
          <div key={i} className="s2-ov">
            <div className="s2-ov-row">
              <select value={o.type} onChange={(e) => put(i, normOv({ ...o, type: e.target.value as Ov["type"] }))} aria-label="Type">
                <option value="text">Text</option>
                <option value="clock">Clock</option>
                <option value="counter">Counter</option>
              </select>
              {o.type === "text" ? (
                <input className="s2-ov-main" value={o.text} maxLength={200} placeholder="text" onChange={(e) => put(i, { text: e.target.value })} />
              ) : o.type === "clock" ? (
                <input
                  className="s2-ov-main s2-mono"
                  value={o.format}
                  maxLength={64}
                  title="strftime: %H:%M:%S, %Y-%m-%d, %a %d %b …"
                  onChange={(e) => put(i, { format: e.target.value })}
                />
              ) : (
                <select className="s2-ov-main" value={o.mode} onChange={(e) => put(i, { mode: e.target.value as Ov["mode"] })}>
                  <option value="time">Running time</option>
                  <option value="frames">Frame count</option>
                </select>
              )}
              <button type="button" className="s2-icon-btn sm" onClick={() => move(i, -1)} aria-label="Up" title="Draw earlier (below)">
                <i className="fa-solid fa-chevron-up" aria-hidden />
              </button>
              <button type="button" className="s2-icon-btn sm" onClick={() => move(i, 1)} aria-label="Down" title="Draw later (on top)">
                <i className="fa-solid fa-chevron-down" aria-hidden />
              </button>
              <button type="button" className="s2-icon-btn sm" onClick={() => onChange(list.filter((_, k) => k !== i))} aria-label="Remove">
                <i className="fa-solid fa-xmark" aria-hidden />
              </button>
            </div>
            <div className="s2-ov-row">
              <label title="Text height, % of the picture height">
                Size %
                <input type="number" min={1} max={30} step={0.5} value={o.size} onChange={(e) => put(i, { size: Number(e.target.value) })} />
              </label>
              <label>
                Place
                <select
                  value={spot}
                  onChange={(e) => {
                    const s = SPOTS.find(([n]) => n === e.target.value);
                    if (s) put(i, { x: s[1], y: s[2] });
                  }}
                >
                  {spot ? null : <option value="">Custom</option>}
                  {SPOTS.map(([n]) => (
                    <option key={n} value={n}>
                      {n}
                    </option>
                  ))}
                </select>
              </label>
              <label title="0 = left edge, 50 = centre, 100 = right edge">
                X %
                <input type="number" min={0} max={100} step={1} value={o.x} onChange={(e) => put(i, { x: Number(e.target.value) })} />
              </label>
              <label title="0 = top edge, 50 = middle, 100 = bottom edge">
                Y %
                <input type="number" min={0} max={100} step={1} value={o.y} onChange={(e) => put(i, { y: Number(e.target.value) })} />
              </label>
            </div>
            <div className="s2-ov-row">
              <label>
                Colour
                <input type="color" value={o.color} onChange={(e) => put(i, { color: e.target.value })} />
              </label>
              <label>
                Font
                <select value={o.font} onChange={(e) => put(i, { font: e.target.value })}>
                  <option value="Sans">Sans</option>
                  <option value="Serif">Serif</option>
                  <option value="Monospace">Mono</option>
                </select>
              </label>
              <label title="Darkened box behind the text; 0 = none">
                Box %
                <input type="number" min={0} max={100} step={5} value={o.box} onChange={(e) => put(i, { box: Number(e.target.value) })} />
              </label>
              <label className="s2-check">
                <input type="checkbox" checked={o.bold} onChange={(e) => put(i, { bold: e.target.checked })} /> Bold
              </label>
              <label className="s2-check">
                <input type="checkbox" checked={o.outline} onChange={(e) => put(i, { outline: e.target.checked })} /> Outline
              </label>
            </div>
          </div>
        );
      })}
      {list.length < 8 ? (
        <div className="s2-row">
          <button type="button" className="s2-btn sm" onClick={() => add("text")}>
            + Text
          </button>
          <button type="button" className="s2-btn sm" onClick={() => add("clock")}>
            + Clock
          </button>
          <button type="button" className="s2-btn sm" onClick={() => add("counter")}>
            + Counter
          </button>
        </div>
      ) : null}
    </div>
  );
}

function PlayerDetails({ m, users, onSaved }: { m: ModuleInfo; users: string[]; onSaved: () => void }) {
  const st = m.status;
  const [media, setMedia] = useState<PlayoutMediaItem[]>([]);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    const load = () => fetchPlayoutMedia().then(setMedia).catch(() => {});
    load();
    window.addEventListener("roc-library-changed", load);
    return () => window.removeEventListener("roc-library-changed", load);
  }, []);
  const format = String(m.config.format ?? "1080i50");
  const setFormat = async (v: string) => {
    setError(null);
    try {
      // The playlist stays in the config: the player carries on after the restart.
      await updateModule(m.id, { ...m.config, format: v });
      onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };
  const pb = {
    state: st.playback ?? "stopped",
    items: st.items ?? [],
    index: st.index ?? null,
    looping: st.looping ?? false,
    position_s: st.position_s ?? null,
    duration_s: st.duration_s ?? null,
    error: st.error ?? null,
    format: st.format ?? format,
  };
  return (
    <>
      <p className="s2-muted s2-gpanel-note">
        Plays files from the media library (sound on channels 1–2). Wire it to outputs to send it; they take its format.{onAirNote(users)}
      </p>
      <section className="s2-gsec s2-gform">
        <FormatField value={format} onChange={(v) => void setFormat(v)} />
        {error ? <div className="s2-err">{error}</div> : null}
      </section>
      <section className="s2-gsec">
        <h4>Playlist</h4>
        <PlaybackControls
          pb={pb}
          media={media}
          send={async (body) => {
            await sendModulePlayerCmd(m.id, body);
            onSaved();
          }}
          idle="Starting…"
        />
      </section>
    </>
  );
}

const CONVERT_FORMATS = ["1080i50", "1080p50", "720p50", "1080i5994", "1080p5994", "720p5994"];

/** A converter: what it reads, what it makes and how. */
function ConverterDetails({ m, users, onSaved }: { m: ModuleInfo; users: string[]; onSaved: () => void }) {
  const st = m.status;
  const c = m.config;
  const init = useMemo(
    () => ({
      source: String(c.source ?? ""),
      format: String(c.format ?? "1080p50"),
      deinterlace: String(c.deinterlace ?? "linear"),
      delay: c.audio_delay_ms == null ? "" : String(c.audio_delay_ms),
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [JSON.stringify(c)],
  );
  const [f, setF] = useState(init);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => setF(init), [init]);
  const set = (k: keyof typeof f, v: string) => setF((x) => ({ ...x, [k]: v }));
  const dirty = JSON.stringify(f) !== JSON.stringify(init);
  const save = async () => {
    setBusy(true);
    setError(null);
    try {
      await updateModule(m.id, {
        ...c,
        source: f.source.trim(),
        format: f.format,
        deinterlace: f.deinterlace,
        audio_delay_ms: f.delay.trim() === "" ? null : Number(f.delay),
      });
      onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  const row = (k: string, v: ReactNode) =>
    v == null || v === "" ? null : (
      <div className="s2-kv">
        <span>{k}</span>
        <span>{v}</span>
      </div>
    );
  return (
    <>
      <p className="s2-muted s2-gpanel-note">
        Converts its source to one format: de-interlaces, interlaces and scales (the picture rate stays). Wire an input or module into it, and
        it into outputs; they take its format.{onAirNote(users)}
      </p>
      <section className="s2-gsec">
        <h4>Status</h4>
        {row("state", st.state)}
        {row("source", st.source)}
        {row("conversion", st.input_format ? `${st.input_format} → ${m.video_format ?? st.video_format ?? ""}` : "waiting for the source")}
        {row("steps", st.plan)}
        {row("frames", `${st.frames_in ?? 0} in · ${st.frames ?? 0} out`)}
        {row("time per frame", st.convert_ms != null ? `${st.convert_ms} ms` : null)}
        {row("audio held back", st.audio_delay_ms != null ? `${st.audio_delay_ms} ms` : null)}
        {st.last_error ? <div className="s2-err">{st.last_error}</div> : null}
      </section>
      <section className="s2-gsec s2-gform">
        <h4>Settings</h4>
        <label className="s2-field">
          Source
          <input value={f.source} placeholder="in:1 or module:ID" onChange={(e) => set("source", e.target.value)} />
        </label>
        <label className="s2-field">
          Format
          <select value={f.format} onChange={(e) => set("format", e.target.value)}>
            {CONVERT_FORMATS.map((x) => (
              <option key={x} value={x}>
                {x}
              </option>
            ))}
          </select>
        </label>
        <label className="s2-field">
          De-interlace
          <select value={f.deinterlace} onChange={(e) => set("deinterlace", e.target.value)}>
            <option value="linear">Linear (interpolated lines)</option>
            <option value="double">Line doubling</option>
          </select>
        </label>
        <label className="s2-field">
          Audio delay (ms)
          <input value={f.delay} placeholder="auto" inputMode="numeric" onChange={(e) => set("delay", e.target.value)} />
        </label>
        <div className="s2-row">
          <button className="s2-btn" disabled={busy || !dirty} onClick={() => void save()}>
            Save
          </button>
        </div>
        {error ? <div className="s2-err">{error}</div> : null}
      </section>
    </>
  );
}

function MxlSourceDetails({ m, users }: { m: ModuleInfo; users: string[] }) {
  const st = m.status;
  const row = (k: string, v: ReactNode) =>
    v == null || v === "" ? null : (
      <div className="s2-kv">
        <span>{k}</span>
        <span>{v}</span>
      </div>
    );
  return (
    <>
      <p className="s2-muted s2-gpanel-note">
        Reads MXL flows from shared memory and publishes them as <code>{m.stream}</code>. Wire it to an output to send it.
        {users.length ? ` On air on ${users.join(", ")}.` : ""}
      </p>
      <section className="s2-gsec">
        <h4>Flows</h4>
        {row("video", st.video_flow ? `${st.video_label ?? ""} ${st.video_format ? `· ${st.video_format}` : ""}`.trim() || st.video_flow : "none")}
        {st.video_flow ? row("video id", <code>{st.video_flow}</code>) : null}
        {row("audio", st.audio_flow ? `${st.audio_label ?? ""} ${st.audio_channels ? `· ${st.audio_channels} ch (first 8 used)` : ""}`.trim() || st.audio_flow : "none")}
        {st.audio_flow ? row("audio id", <code>{st.audio_flow}</code>) : null}
      </section>
      <section className="s2-gsec">
        <h4>Status</h4>
        {row("state", st.state)}
        {st.video_flow ? row("grains read", `${st.grains ?? 0} · missed ${st.grains_missed ?? 0} · resyncs ${st.video_resyncs ?? 0}`) : null}
        {st.audio_flow ? row("audio chunks", `${st.audio_chunks ?? 0} · missed ${st.audio_missed ?? 0} · resyncs ${st.audio_resyncs ?? 0}`) : null}
        {st.last_error ? <div className="s2-err">{st.last_error}</div> : null}
      </section>
    </>
  );
}

function PublishDetails({ m, canSend, onAdded }: { m: ModuleInfo; canSend: boolean; onAdded: () => void }) {
  const st = m.status;
  const p = published(m);
  const row = (k: string, v: ReactNode) =>
    v == null || v === "" ? null : (
      <div className="s2-kv">
        <span>{k}</span>
        <span>{v}</span>
      </div>
    );
  return (
    <>
      <p className="s2-muted s2-gpanel-note">
        {p?.role === "out" ? `Publishes what TX ${p.device} sends` : `Publishes RX ${p?.device ?? "?"}`} as MXL flows in shared memory, for other
        MXL applications on this host (or across the fabric) to read.
      </p>
      <section className="s2-gsec">
        <h4>Flows</h4>
        {row("domain", st.domain ? <code>{st.domain}</code> : null)}
        {row("video", st.video_flow ? <code>{st.video_flow}</code> : "not yet")}
        {row("format", st.video_format)}
        {row("audio", st.audio_flow ? <code>{st.audio_flow}</code> : "not yet")}
      </section>
      <section className="s2-gsec">
        <h4>Status</h4>
        {row("state", st.state)}
        {row("grains", `${st.grains ?? 0}${st.grains_repeated_index ? ` · repeated index ${st.grains_repeated_index}` : ""}`)}
        {row("samples", st.samples ?? 0)}
        {row("dropped", `video ${st.dropped_video ?? 0} · audio ${st.dropped_audio ?? 0}`)}
        {st.untimed ? row("untimed", st.untimed) : null}
        {row("errors", st.errors ?? 0)}
        {st.last_error ? <div className="s2-err">{st.last_error}</div> : null}
      </section>
      {canSend ? <SendForm stream={String(m.config.stream ?? "")} onAdded={onAdded} /> : null}
    </>
  );
}

const PROVIDERS: [string, string][] = [
  ["", "Best available"],
  ["tcp", "TCP"],
  ["verbs", "RDMA (verbs)"],
  ["efa", "EFA"],
  ["shm", "Shared memory (same host)"],
];

/** Where an `mxl-send` module sends: the receiver and the local fabric interface. */
function SendFields({
  f,
  set,
}: {
  f: { receiver: string; node: string; provider: string };
  set: (k: "receiver" | "node" | "provider", v: string) => void;
}) {
  return (
    <>
      <label className="s2-field">
        Receiver
        <input value={f.receiver} placeholder="host:5100" onChange={(e) => set("receiver", e.target.value)} />
      </label>
      <label className="s2-field">
        Local address
        <input value={f.node} placeholder="best interface" onChange={(e) => set("node", e.target.value)} />
      </label>
      <label className="s2-field">
        Transport
        <select value={f.provider} onChange={(e) => set("provider", e.target.value)}>
          {PROVIDERS.map(([v, l]) => (
            <option key={v} value={v}>
              {l}
            </option>
          ))}
        </select>
      </label>
    </>
  );
}

/** Add an `mxl-send` module for a published stream. */
function SendForm({ stream, onAdded }: { stream: string; onAdded: () => void }) {
  const [f, setF] = useState({ receiver: "", node: "", provider: "" });
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const add = async () => {
    setBusy(true);
    setError(null);
    try {
      await addModule("mxl-send", { stream, receiver: f.receiver.trim(), node: f.node.trim() || null, provider: f.provider || null });
      setF({ receiver: "", node: "", provider: "" });
      onAdded();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <section className="s2-gsec s2-gform">
      <h4>Send to another host</h4>
      <p className="s2-muted">Over MXL fabrics into a roc-mxl-receiver there. It follows format changes: the receiver gets a flow per format.</p>
      <SendFields f={f} set={(k, v) => setF((x) => ({ ...x, [k]: v }))} />
      <div className="s2-row">
        <button className="s2-btn" disabled={busy || !f.receiver.trim()} onClick={() => void add()}>
          <i className="fa-solid fa-paper-plane" /> Send
        </button>
      </div>
      {error ? <div className="s2-err">{error}</div> : null}
    </section>
  );
}

/** An `mxl-send` module: where it sends and how each medium is doing. */
function SendDetails({ m, onSaved }: { m: ModuleInfo; onSaved: () => void }) {
  const st = m.status;
  const c = m.config;
  const init = useMemo(
    () => ({ receiver: String(c.receiver ?? ""), node: String(c.node ?? ""), provider: String(c.provider ?? "") }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [JSON.stringify(c)],
  );
  const [f, setF] = useState(init);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => setF(init), [init]);
  const dirty = JSON.stringify(f) !== JSON.stringify(init);
  const save = async () => {
    setBusy(true);
    setError(null);
    try {
      await updateModule(m.id, { ...c, receiver: f.receiver.trim(), node: f.node.trim() || null, provider: f.provider || null });
      onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  const row = (k: string, v: ReactNode) =>
    v == null || v === "" ? null : (
      <div className="s2-kv">
        <span>{k}</span>
        <span>{v}</span>
      </div>
    );
  const lane = (name: string, l: MxlSendLane | undefined, unit: string) =>
    l ? (
      <section className="s2-gsec" key={name}>
        <h4>{name}</h4>
        {row("state", l.state)}
        {row("flow", l.flow ? <code>{l.flow}</code> : null)}
        {row(unit, unit === "samples" ? l.samples : l.transfers)}
        {row("connections", l.links)}
        {l.skips || l.stalls ? row("skipped / stalled", `${l.skips} / ${l.stalls}`) : null}
        {l.last_error ? <div className="s2-err">{l.last_error}</div> : null}
      </section>
    ) : null;
  return (
    <>
      <p className="s2-muted s2-gpanel-note">
        Sends {sentName(m)} (as published to MXL) to {String(c.receiver ?? "?")} over MXL fabrics. When the format changes, the receiver gets that
        format&apos;s flow.
      </p>
      {lane("Video", st.video, "grains")}
      {lane("Audio", st.audio, "samples")}
      <section className="s2-gsec s2-gform">
        <h4>Link</h4>
        <SendFields f={f} set={(k, v) => setF((x) => ({ ...x, [k]: v }))} />
        <div className="s2-row">
          <button className="s2-btn" disabled={busy || !dirty || !f.receiver.trim()} onClick={() => void save()}>
            Save
          </button>
        </div>
        {error ? <div className="s2-err">{error}</div> : null}
      </section>
    </>
  );
}

/** The MXL domain's flows, paired by group (video + audio); pick some to read as a new MXL source. */
function MxlBrowser({ onCreate, onClose }: { onCreate: (id: string) => void; onClose: () => void }) {
  const [flows, setFlows] = useState<MxlFlowInfo[] | null>(null);
  const [domain, setDomain] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const load = useCallback(() => {
    setError(null);
    fetchMxlFlows()
      .then((r) => {
        setFlows(r.flows);
        setDomain(r.domain);
      })
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, []);
  useEffect(load, [load]);
  const groups = useMemo(() => {
    const g = new Map<string, MxlFlowInfo[]>();
    for (const f of flows ?? []) {
      if (f.kind !== "video" && f.kind !== "audio") continue;
      const k = f.group ?? f.id;
      g.set(k, [...(g.get(k) ?? []), f]);
    }
    return [...g.entries()];
  }, [flows]);
  const add = async (video?: string, audio?: string) => {
    setBusy(true);
    setError(null);
    try {
      const r = await addModule("mxl-source", { video: video ?? null, audio: audio ?? null });
      onCreate(r.id);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="s2-mxl-browser" onClick={(e) => e.stopPropagation()}>
      <div className="s2-mxl-head">
        <span>
          MXL flows <span className="s2-muted">{domain}</span>
        </span>
        <span className="s2-gactions">
          <button type="button" className="s2-btn sm" onClick={load} disabled={busy}>
            Refresh
          </button>
          <button type="button" className="s2-btn sm" onClick={onClose}>
            Close
          </button>
        </span>
      </div>
      {error ? <div className="s2-err">{error}</div> : null}
      {flows && groups.length === 0 ? <p className="s2-muted">No video or audio flows in the domain.</p> : null}
      {groups.map(([name, fs]) => {
        const v = fs.find((f) => f.kind === "video");
        const a = fs.find((f) => f.kind === "audio");
        return (
          <div key={name} className="s2-mxl-group">
            <div className="s2-mxl-gname">
              <span title={name}>{name}</span>
              {fs.some((f) => f.ours) ? <span className="s2-chip">this engine</span> : null}
              {v && a ? (
                <button type="button" className="s2-btn sm primary" disabled={busy} onClick={() => add(v.id, a.id)}>
                  Add video + audio
                </button>
              ) : null}
            </div>
            {fs.map((f) => (
              <div key={f.id} className="s2-mxl-flow">
                <span className={`s2-dot ${f.active ? "ok" : "none"}`} title={f.active ? "being written" : "not written in the last 2 s"} />
                <span className="s2-mxl-kind">{f.kind}</span>
                <span className="s2-mxl-label" title={`${f.id}\n${f.description ?? ""}`}>
                  {f.label ?? f.id}
                </span>
                <span className="s2-muted">
                  {f.kind === "video" ? (f.video_format ?? f.media_type) : `${f.channels ?? "?"} ch · ${f.media_type}`}
                  {f.modules.length ? ` · read by ${f.modules.join(", ")}` : ""}
                </span>
                <button
                  type="button"
                  className="s2-btn sm"
                  disabled={busy}
                  onClick={() => (f.kind === "video" ? add(f.id, undefined) : add(undefined, f.id))}
                >
                  Add
                </button>
              </div>
            ))}
          </div>
        );
      })}
    </div>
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

function AddChannel({ inputs, initial, onDone }: { inputs: number[]; initial?: number; onDone: () => void }) {
  const { refresh } = useSt2110();
  const [name, setName] = useState("");
  const [input, setInput] = useState<number | "">(initial ?? inputs[0] ?? "");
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
