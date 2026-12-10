"use client";

import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import {
  fetchSt2110Full,
  fetchSt2110Outputs,
  type St2110Outputs,
  type St2110StatusWithSenders,
  type St2110Stream,
} from "@/lib/api";
import { mediaURL } from "@/lib/mediaBase";

const POLL_MS = 2000;

type St2110State = {
  status: St2110StatusWithSenders | null;
  outputs: St2110Outputs | null;
  /** Bumps every second: append to snapshot URLs so they refresh. */
  tick: number;
  refresh: () => void;
  error: string | null;
};

const Ctx = createContext<St2110State>({ status: null, outputs: null, tick: 0, refresh: () => {}, error: null });

export function St2110Provider({ children }: { children: ReactNode }) {
  const [status, setStatus] = useState<St2110StatusWithSenders | null>(null);
  const [outputs, setOutputs] = useState<St2110Outputs | null>(null);
  const [tick, setTick] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const busy = useRef(false);

  const refresh = useCallback(async () => {
    if (busy.current) return;
    busy.current = true;
    try {
      const [s, o] = await Promise.all([fetchSt2110Full(), fetchSt2110Outputs()]);
      setStatus(s);
      setOutputs(o);
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      busy.current = false;
    }
  }, []);

  useEffect(() => {
    refresh();
    const p = setInterval(refresh, POLL_MS);
    const t = setInterval(() => {
      if (document.visibilityState === "visible") setTick((n) => n + 1);
    }, 1000);
    return () => {
      clearInterval(p);
      clearInterval(t);
    };
  }, [refresh]);

  const value = useMemo(() => ({ status, outputs, tick, refresh, error }), [status, outputs, tick, refresh, error]);
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}

export function useSt2110(): St2110State {
  return useContext(Ctx);
}

/** The video receive stream of input `n`, if routed. */
export function inputStream(status: St2110StatusWithSenders | null, n: number | null): St2110Stream | undefined {
  if (!status || n == null) return undefined;
  return status.streams.find((s) => s.device === n && s.kind === "video");
}

export type Signal = { state: "ok" | "warn" | "none" | "unrouted"; label: string };

export function signalOf(s: St2110Stream | undefined): Signal {
  if (!s) return { state: "unrouted", label: "Not routed" };
  const st = s.status;
  if (!st.running) return { state: "none", label: st.error ? "Error" : "Stopped" };
  if (st.units_per_sec < 1) return { state: "none", label: "No signal" };
  if (st.stats && !st.stats.ok) return { state: "warn", label: "Loss" };
  return { state: "ok", label: "OK" };
}

export function snapshotURL(path: string, tick: number): string {
  return mediaURL(`${path}?t=${tick}`);
}

export const FIXED_FORMATS = ["1080p50", "1080i50", "1080p25", "720p50", "1080p5994", "1080i5994", "1080p2997", "720p5994"];

export function sourceKind(source: string): "test" | "multiview" | "playback" | "tc" | "channel" | "module" | "other" {
  if (source === "test") return "test";
  if (source.startsWith("module:")) return "module";
  if (source.startsWith("multiview")) return "multiview";
  if (source === "playback") return "playback";
  if (source.startsWith("tc:")) return "tc";
  if (/^(channel|rx|input):/.test(source)) return "channel";
  return "other";
}

/** A multiviewer: `cols`×`rows` tiles (row by row, 0 = empty), sound from `audio`. */
export type MvSpec = { cols: number; rows: number; tiles: number[]; audio: number };

export const MV_MAX = 4;

export function mvBlock(first: number): MvSpec {
  return { cols: 4, rows: 4, tiles: Array.from({ length: 16 }, (_, i) => first + i), audio: first };
}

/** Parse a `multiview…` source as the engine does; null if it is not one. */
export function parseMv(source: string): MvSpec | null {
  if (!source.startsWith("multiview")) return null;
  const rest = source.slice("multiview".length).trim();
  if (!rest) return mvBlock(1);
  const n = rest.match(/^:\s*(\d+)\s*$/);
  if (n) return mvBlock(Number(n[1]));
  const g = rest.match(/^:\s*(\d)\s*[xX]\s*(\d)\s*:([^@]*)(?:@\s*(\d+))?\s*$/);
  if (!g) return null;
  const cols = Number(g[1]);
  const rows = Number(g[2]);
  const tiles = g[3].split(",").map((t) => (t.trim() === "-" ? 0 : Number(t.trim()) || 0));
  return mvResize({ cols, rows, tiles, audio: Number(g[4]) || 0 }, cols, rows);
}

/** Same tiles in reading order on a new grid; sound stays if still shown. */
export function mvResize(s: MvSpec, cols: number, rows: number): MvSpec {
  const tiles = Array.from({ length: cols * rows }, (_, i) => s.tiles[i] ?? 0);
  const first = tiles.find((t) => t > 0) ?? 0;
  return { cols, rows, tiles, audio: tiles.includes(s.audio) && s.audio > 0 ? s.audio : first };
}

/** Inputs shown, without empties or repeats. */
export function mvInputs(s: MvSpec): number[] {
  return [...new Set(s.tiles.filter((t) => t > 0))];
}

/** The sender source for `s` (`multiview:N` for the classic 4×4 block). */
export function mvSource(s: MvSpec): string {
  const t0 = s.tiles[0];
  if (s.cols === 4 && s.rows === 4 && t0 > 0 && s.audio === t0 && s.tiles.every((t, i) => t === t0 + i)) return `multiview:${t0}`;
  const t = [...s.tiles];
  while (t.length && t[t.length - 1] === 0) t.pop();
  const first = t.find((x) => x > 0);
  return `multiview:${s.cols}x${s.rows}:${t.map((x) => (x > 0 ? String(x) : "-")).join(",")}${s.audio > 0 && s.audio !== first ? `@${s.audio}` : ""}`;
}

/** "4×4 · RX 1–16", "2×2 · RX 3, 7, 9". */
export function mvDescribe(s: MvSpec): string {
  const ins = mvInputs(s);
  const seq = ins.length > 2 && ins.every((v, i) => v === ins[0] + i);
  const list = ins.length === 0 ? "empty" : seq ? `RX ${ins[0]}–${ins[ins.length - 1]}` : `RX ${ins.join(", ")}`;
  return `${s.cols}×${s.rows} · ${list}`;
}

/** The module id of a `module:ID` source. */
export function sourceModule(source: string): string | null {
  const m = source.match(/^module:\s*([A-Za-z0-9_-]+)$/);
  return m ? m[1] : null;
}

export function sourceInput(source: string): number | null {
  const m = source.match(/^(?:channel|rx|input|tc):\s*(\d+)$/);
  return m ? Number(m[1]) : null;
}

export function fmtDuration(s: number | null | undefined): string {
  if (s == null || !Number.isFinite(s)) return "--:--";
  const t = Math.max(0, Math.floor(s));
  const h = Math.floor(t / 3600);
  const m = Math.floor((t % 3600) / 60);
  const sec = t % 60;
  const mm = String(m).padStart(2, "0");
  const ss = String(sec).padStart(2, "0");
  return h ? `${h}:${mm}:${ss}` : `${mm}:${ss}`;
}
