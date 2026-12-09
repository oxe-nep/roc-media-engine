/**
 * Meter scales, loudness standards and ballistics for the audio monitor.
 *
 * Bar graphs get a peak value per channel 25×/s from the engine (true peak
 * or sample peak, dBFS); rise is instant and the fall-back, peak hold and
 * over indication happen here, per display frame.
 */

export interface PeakScale {
  id: string;
  label: string;
  /** dBFS at the bottom / top of the bar. */
  min: number;
  max: number;
  /** Labelled marks, dBFS. */
  marks: number[];
  /** Mark text = dBFS − ref (0 for dBFS scales). */
  ref: number;
  /** Fall-back, dB per second. */
  fall: number;
  /** Use true peak (else sample peak). */
  truePeak: boolean;
  /** Colour zones (dBFS where yellow / red start). */
  warn: number;
  over: number;
  /** Upper part of the bar a dB range gets (expanded top, like hardware meters). */
  knee: { db: number; at: number } | null;
}

export const PEAK_SCALES: PeakScale[] = [
  {
    id: "dbtp",
    label: "True peak dBTP",
    min: -60,
    max: 0,
    marks: [0, -3, -6, -9, -12, -15, -18, -21, -24, -30, -40, -50, -60],
    ref: 0,
    // IEC 60268-18: 20 dB in 1.7 s.
    fall: 20 / 1.7,
    truePeak: true,
    warn: -9,
    over: -1,
    knee: { db: -30, at: 0.2 },
  },
  {
    id: "ebu",
    label: "EBU digital (−18 dBFS = 0)",
    min: -42,
    max: 0,
    marks: [0, -6, -9, -12, -15, -18, -21, -24, -30, -36, -42],
    ref: -18,
    // EBU PPM type IIb: 24 dB in 2.8 s.
    fall: 24 / 2.8,
    truePeak: false,
    warn: -9,
    over: -1,
    knee: null,
  },
  {
    id: "nordic",
    label: "Nordic (−18 dBFS = 0)",
    min: -54,
    max: -9,
    marks: [-9, -12, -15, -18, -21, -24, -30, -36, -42, -48, -54],
    ref: -18,
    fall: 20 / 1.7,
    truePeak: false,
    warn: -15,
    over: -9,
    knee: { db: -36, at: 0.2 },
  },
  {
    id: "din",
    label: "DIN (−9 dBFS = 0)",
    min: -59,
    max: -4,
    marks: [-4, -9, -14, -19, -29, -39, -49, -59],
    ref: -9,
    // DIN 45406: 20 dB in 1.5 s.
    fall: 20 / 1.5,
    truePeak: false,
    warn: -14,
    over: -9,
    knee: { db: -39, at: 0.2 },
  },
];

/** 0..1 position of `db` on the bar (bottom = 0). */
export function barPos(s: PeakScale, db: number): number {
  const v = Math.max(s.min, Math.min(s.max, db));
  if (!s.knee) return (v - s.min) / (s.max - s.min);
  const { db: k, at } = s.knee;
  if (v <= k) return ((v - s.min) / (k - s.min)) * at;
  return at + ((v - k) / (s.max - k)) * (1 - at);
}

export interface LoudnessStandard {
  id: string;
  label: string;
  target: number;
  /** ± LU around the target for "on target". */
  tol: number;
  /** Max true peak, dBTP. */
  tpMax: number;
  unit: "LUFS" | "LKFS";
}

export const STANDARDS: LoudnessStandard[] = [
  { id: "r128", label: "EBU R128 (−23)", target: -23, tol: 1, tpMax: -1, unit: "LUFS" },
  { id: "a85", label: "ATSC A/85 (−24)", target: -24, tol: 2, tpMax: -2, unit: "LKFS" },
  { id: "s16", label: "Streaming (−16)", target: -16, tol: 1, tpMax: -1, unit: "LUFS" },
  { id: "s14", label: "Streaming (−14)", target: -14, tol: 1, tpMax: -1, unit: "LUFS" },
];

export interface LoudnessScale {
  id: string;
  label: string;
  /** LU relative to the target. */
  min: number;
  max: number;
  marks: number[];
}

export const LOUDNESS_SCALES: LoudnessScale[] = [
  { id: "ebu9", label: "EBU +9", min: -18, max: 9, marks: [9, 6, 3, 0, -3, -6, -9, -12, -15, -18] },
  { id: "ebu18", label: "EBU +18", min: -36, max: 18, marks: [18, 12, 6, 0, -6, -12, -18, -24, -30, -36] },
];

/** Value colour against the standard. */
export function loudColour(lu: number | null | undefined, st: LoudnessStandard): string {
  if (lu == null) return "var(--am-dim)";
  if (lu > st.tol) return "var(--am-red)";
  if (lu >= -st.tol) return "var(--am-green)";
  return "var(--am-blue)";
}

/** Bar-graph state of one channel. */
export class Ballistic {
  value = -Infinity;
  hold = -Infinity;
  holdAt = 0;
  overAt = -Infinity;
  /** Highest peak since reset (shown above the bar). */
  max = -Infinity;

  /** A new reading (dBFS, or null for silence) at time `now` (ms). */
  feed(db: number | null, now: number, s: PeakScale) {
    const v = db ?? -Infinity;
    if (v > this.value) this.value = v;
    if (v >= this.hold) {
      this.hold = v;
      this.holdAt = now;
    }
    if (v > this.max) this.max = v;
    if (v >= s.over) this.overAt = now;
  }

  /** Advance the fall-back by `dt` ms; hold for `holdMs` (Infinity = until reset). */
  step(dt: number, now: number, s: PeakScale, holdMs: number) {
    if (this.value > -Infinity) {
      this.value -= (s.fall * dt) / 1000;
      if (this.value < s.min - 1) this.value = -Infinity;
    }
    if (holdMs !== Infinity && now - this.holdAt > holdMs) {
      this.hold = this.value;
      this.holdAt = now;
    }
  }

  reset() {
    this.hold = -Infinity;
    this.max = -Infinity;
    this.overAt = -Infinity;
  }
}

export function fmtDb(v: number | null | undefined, digits = 1): string {
  if (v == null || !isFinite(v)) return "−∞";
  const s = v.toFixed(digits);
  return v > 0 ? `+${s}` : s.replace("-", "−");
}

export function fmtDur(sec: number): string {
  const h = Math.floor(sec / 3600);
  const m = Math.floor((sec % 3600) / 60);
  const s = Math.floor(sec % 60);
  const p = (n: number) => String(n).padStart(2, "0");
  return h ? `${h}:${p(m)}:${p(s)}` : `${p(m)}:${p(s)}`;
}
