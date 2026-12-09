import { Ballistic, type PeakScale } from "./scales";

export const CHANNELS = 16;

export type Layout = "mono" | "stereo" | "5.1";

export interface Program {
  layout: Layout;
  /** First channel, 0-based. */
  first: number;
}

/** One frame from `/api/meter/ws` (50/s). Levels in dBFS / dBTP / LUFS. */
export interface MeterFrame {
  t: "m";
  ch: number;
  sig: boolean;
  sp: (number | null)[];
  tp: (number | null)[];
  corr: (number | null)[];
  prog: Program;
  run: boolean;
  dur: number;
  m: number | null;
  s: number | null;
  i: number | null;
  lra: number | null;
  m_max: number | null;
  s_max: number | null;
  tp_max: number | null;
  drop: number;
  /** Goniometer points of the chosen pair: l, r, l, r … (i16, 16 kHz). */
  g: number[];
}

export interface HistPoint {
  /** ms since epoch */
  t: number;
  m: number | null;
  s: number | null;
  i: number | null;
}

/** 5 points per second (frames come 50/s), one hour. */
const HIST_EVERY = 10;
const HIST_MAX = 3600 * 5;

/**
 * What the canvases draw from. Updated per WebSocket frame, read per
 * animation frame, so drawing never waits on React.
 */
export class MeterStore {
  frame: MeterFrame | null = null;
  bars: Ballistic[] = Array.from({ length: CHANNELS }, () => new Ballistic());
  /** Goniometer point sets not drawn yet. */
  gonio: number[][] = [];
  hist: HistPoint[] = [];
  private histN = 0;
  private histM: number | null = null;
  lastFrameAt = 0;

  feed(f: MeterFrame, scale: PeakScale) {
    const now = performance.now();
    this.frame = f;
    this.lastFrameAt = now;
    const src = scale.truePeak ? f.tp : f.sp;
    for (let i = 0; i < CHANNELS; i++) this.bars[i].feed(src[i] ?? null, now, scale);
    if (f.g.length) {
      this.gonio.push(f.g);
      if (this.gonio.length > 8) this.gonio.shift();
    }
    // History: max momentary of the last 5 frames, latest short-term / integrated.
    if (f.m != null) this.histM = this.histM == null ? f.m : Math.max(this.histM, f.m);
    if (++this.histN >= HIST_EVERY) {
      this.hist.push({ t: Date.now(), m: this.histM, s: f.s, i: f.i });
      if (this.hist.length > HIST_MAX) this.hist.splice(0, this.hist.length - HIST_MAX);
      this.histN = 0;
      this.histM = null;
    }
  }

  resetPeaks() {
    this.bars.forEach((b) => b.reset());
  }

  clearHistory() {
    this.hist = [];
  }
}

export function programChannels(p: Program): number[] {
  const w = p.layout === "mono" ? 1 : p.layout === "stereo" ? 2 : 6;
  return Array.from({ length: w }, (_, i) => p.first + i);
}

export function programLabel(p: Program): string {
  const a = p.first + 1;
  if (p.layout === "mono") return `Mono ${a}`;
  if (p.layout === "stereo") return `Stereo ${a}/${a + 1}`;
  return `5.1 ${a}–${a + 5}`;
}

/** Program choices for `ch` channels. */
export function programOptions(ch: number): Program[] {
  const n = Math.max(2, Math.min(CHANNELS, ch || CHANNELS));
  const out: Program[] = [];
  for (let i = 0; i + 1 < n; i += 2) out.push({ layout: "stereo", first: i });
  for (let i = 0; i + 5 < n; i += 2) out.push({ layout: "5.1", first: i });
  for (let i = 0; i < n; i++) out.push({ layout: "mono", first: i });
  return out;
}
