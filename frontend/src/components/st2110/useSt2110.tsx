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

export function sourceKind(source: string): "test" | "multiview" | "playback" | "tc" | "channel" | "other" {
  if (source === "test") return "test";
  if (source.startsWith("multiview")) return "multiview";
  if (source === "playback") return "playback";
  if (source.startsWith("tc:")) return "tc";
  if (/^(channel|rx|input):/.test(source)) return "channel";
  return "other";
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
