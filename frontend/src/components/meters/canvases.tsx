"use client";

import { useEffect, useRef } from "react";
import { barPos, type LoudnessScale, type LoudnessStandard, type PeakScale } from "./scales";
import { CHANNELS, type MeterStore } from "./store";

type Draw = (ctx: CanvasRenderingContext2D, w: number, h: number, now: number) => void;

/** A canvas redrawn every animation frame at device resolution. */
function useCanvas(draw: Draw) {
  const ref = useRef<HTMLCanvasElement>(null);
  const drawRef = useRef(draw);
  useEffect(() => {
    drawRef.current = draw;
  });
  useEffect(() => {
    const c = ref.current;
    if (!c) return;
    let raf = 0;
    let w = 0;
    let h = 0;
    let dpr = 1;
    const ro = new ResizeObserver(() => {
      const r = c.getBoundingClientRect();
      dpr = window.devicePixelRatio || 1;
      w = r.width;
      h = r.height;
      c.width = Math.max(1, Math.round(w * dpr));
      c.height = Math.max(1, Math.round(h * dpr));
    });
    ro.observe(c);
    const loop = (t: number) => {
      const ctx = c.getContext("2d");
      if (ctx && w > 0 && h > 0) {
        ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
        drawRef.current(ctx, w, h, t);
      }
      raf = requestAnimationFrame(loop);
    };
    raf = requestAnimationFrame(loop);
    return () => {
      cancelAnimationFrame(raf);
      ro.disconnect();
    };
  }, []);
  return ref;
}

const C = {
  bg: "#0b0c0e",
  well: "#16181b",
  grid: "#2a2d31",
  text: "#9aa0a6",
  textHi: "#e8eaed",
  green: "#3ccf5a",
  greenDim: "#0f1f13",
  yellow: "#f2c230",
  yellowDim: "#241e0c",
  red: "#ff4136",
  redDim: "#2a0f0d",
  blue: "#3d9cf0",
  blueDim: "#0c1a28",
  prog: "#f2c230",
};

const fmt = (v: number) => (v > 0 ? `+${v}` : `${v}`).replace("-", "−");

// ---------------------------------------------------------------- bar graph

export interface BarProps {
  store: MeterStore;
  scale: PeakScale;
  holdMs: number;
  program: number[];
  std: LoudnessStandard;
  lscale: LoudnessScale;
  relative: boolean;
  onReset: () => void;
}

/** 16 channel bars (with hold, max and over) plus the program's M / S / I bars. */
export function Bargraph(p: BarProps) {
  const last = useRef(0);
  const ref = useCanvas((ctx, w, h, now) => {
    const { store, scale, holdMs, program, std, lscale } = p;
    const dt = last.current ? Math.min(100, now - last.current) : 0;
    last.current = now;
    const f = store.frame;
    const stale = !f || now - store.lastFrameAt > 1000;
    const nch = f?.ch ?? CHANNELS;

    ctx.fillStyle = C.bg;
    ctx.fillRect(0, 0, w, h);

    const top = 34;
    const bottom = h - 22;
    const barH = bottom - top;
    const scaleW = 30;
    const loudW = Math.min(150, w * 0.17);
    const chAreaW = w - scaleW * 2 - loudW - 12;
    const slot = chAreaW / CHANNELS;
    const bw = Math.max(4, slot * 0.62);
    const x0 = scaleW;

    // Scale marks.
    ctx.font = "11px system-ui, sans-serif";
    ctx.textBaseline = "middle";
    for (const m of scale.marks) {
      const y = bottom - barPos(scale, m) * barH;
      ctx.strokeStyle = C.grid;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(x0, y + 0.5);
      ctx.lineTo(x0 + chAreaW, y + 0.5);
      ctx.stroke();
      ctx.fillStyle = m === scale.ref ? C.textHi : C.text;
      ctx.textAlign = "right";
      ctx.fillText(fmt(m - scale.ref), x0 - 5, y);
      ctx.textAlign = "left";
      ctx.fillText(fmt(m - scale.ref), x0 + chAreaW + 4, y);
    }

    const yWarn = bottom - barPos(scale, scale.warn) * barH;
    const yOver = bottom - barPos(scale, scale.over) * barH;

    for (let i = 0; i < CHANNELS; i++) {
      const b = store.bars[i];
      b.step(dt, now, scale, holdMs);
      const x = x0 + i * slot + (slot - bw) / 2;
      const present = i < nch;
      // Unlit well with dim zones.
      ctx.fillStyle = C.greenDim;
      ctx.fillRect(x, yWarn, bw, bottom - yWarn);
      ctx.fillStyle = C.yellowDim;
      ctx.fillRect(x, yOver, bw, yWarn - yOver);
      ctx.fillStyle = C.redDim;
      ctx.fillRect(x, top, bw, yOver - top);
      if (!present) {
        ctx.fillStyle = "rgba(11,12,14,0.75)";
        ctx.fillRect(x, top, bw, barH);
      }
      if (present && !stale && b.value > -Infinity) {
        const yv = bottom - barPos(scale, b.value) * barH;
        ctx.fillStyle = C.green;
        ctx.fillRect(x, Math.max(yv, yWarn), bw, bottom - Math.max(yv, yWarn));
        if (yv < yWarn) {
          ctx.fillStyle = C.yellow;
          ctx.fillRect(x, Math.max(yv, yOver), bw, yWarn - Math.max(yv, yOver));
        }
        if (yv < yOver) {
          ctx.fillStyle = C.red;
          ctx.fillRect(x, yv, bw, yOver - yv);
        }
      }
      // Peak hold.
      if (present && !stale && b.hold > scale.min) {
        const yh = bottom - barPos(scale, b.hold) * barH;
        ctx.fillStyle = b.hold >= scale.over ? C.red : b.hold >= scale.warn ? C.yellow : C.textHi;
        ctx.fillRect(x, yh - 1, bw, 2);
      }
      // Over lamp.
      const over = now - b.overAt < 2000;
      ctx.fillStyle = over ? C.red : C.redDim;
      ctx.fillRect(x, top - 8, bw, 5);
      // Max peak since reset.
      ctx.textAlign = "center";
      ctx.font = `${slot > 34 ? 11 : 9}px system-ui, sans-serif`;
      ctx.fillStyle = b.max >= scale.over ? C.red : C.text;
      const mx = b.max > -Infinity && present ? (b.max - scale.ref).toFixed(1).replace("-", "−") : "";
      ctx.fillText(mx, x + bw / 2, top - 19);
      // Channel number.
      const inProg = program.includes(i);
      ctx.font = `${inProg ? "600 " : ""}12px system-ui, sans-serif`;
      ctx.fillStyle = inProg ? C.prog : present ? C.text : C.grid;
      ctx.fillText(String(i + 1), x + bw / 2, bottom + 11);
      if (inProg) {
        ctx.fillStyle = C.prog;
        ctx.fillRect(x, bottom + 19, bw, 2);
      }
    }

    // Loudness bars: M, S, I relative to the target.
    const lx = x0 + chAreaW + scaleW + 10;
    const lslot = loudW / 3;
    const lbw = lslot * 0.62;
    const lpos = (lu: number) => (Math.max(lscale.min, Math.min(lscale.max, lu)) - lscale.min) / (lscale.max - lscale.min);
    const yTolHi = bottom - lpos(std.tol) * barH;
    const yTolLo = bottom - lpos(-std.tol) * barH;
    ctx.font = "11px system-ui, sans-serif";
    for (const m of lscale.marks) {
      const y = bottom - lpos(m) * barH;
      ctx.strokeStyle = C.grid;
      ctx.beginPath();
      ctx.moveTo(lx, y + 0.5);
      ctx.lineTo(lx + loudW, y + 0.5);
      ctx.stroke();
      ctx.fillStyle = m === 0 ? C.textHi : C.text;
      ctx.textAlign = "left";
      ctx.fillText(p.relative ? fmt(m) : String(m + std.target).replace("-", "−"), lx + loudW + 3, y);
    }
    const vals: [string, number | null | undefined][] = [
      ["M", f?.m],
      ["S", f?.s],
      ["I", f?.i],
    ];
    vals.forEach(([label, v], k) => {
      const x = lx + k * lslot + (lslot - lbw) / 2;
      ctx.fillStyle = C.blueDim;
      ctx.fillRect(x, yTolLo, lbw, bottom - yTolLo);
      ctx.fillStyle = C.greenDim;
      ctx.fillRect(x, yTolHi, lbw, yTolLo - yTolHi);
      ctx.fillStyle = C.redDim;
      ctx.fillRect(x, top, lbw, yTolHi - top);
      if (v != null && !stale) {
        const lu = v - std.target;
        const yv = bottom - lpos(lu) * barH;
        ctx.fillStyle = C.blue;
        ctx.fillRect(x, Math.max(yv, yTolLo), lbw, bottom - Math.max(yv, yTolLo));
        if (yv < yTolLo) {
          ctx.fillStyle = C.green;
          ctx.fillRect(x, Math.max(yv, yTolHi), lbw, yTolLo - Math.max(yv, yTolHi));
        }
        if (yv < yTolHi) {
          ctx.fillStyle = C.red;
          ctx.fillRect(x, yv, lbw, yTolHi - yv);
        }
      }
      ctx.textAlign = "center";
      ctx.font = "600 12px system-ui, sans-serif";
      ctx.fillStyle = C.textHi;
      ctx.fillText(label, x + lbw / 2, bottom + 11);
    });
    // Target line across the loudness bars.
    const yT = bottom - lpos(0) * barH;
    ctx.strokeStyle = C.textHi;
    ctx.setLineDash([4, 3]);
    ctx.beginPath();
    ctx.moveTo(lx, yT + 0.5);
    ctx.lineTo(lx + loudW, yT + 0.5);
    ctx.stroke();
    ctx.setLineDash([]);

    ctx.textAlign = "left";
    ctx.font = "11px system-ui, sans-serif";
    ctx.fillStyle = C.text;
    ctx.fillText(scale.truePeak ? "dBTP" : scale.ref ? "dB" : "dBFS", 2, 12);
    ctx.textAlign = "right";
    ctx.fillText(p.relative ? "LU" : std.unit, w - 2, 12);
    if (stale) {
      ctx.textAlign = "center";
      ctx.font = "600 15px system-ui, sans-serif";
      ctx.fillStyle = C.red;
      ctx.fillText(f && !f.sig ? "NO AUDIO" : "NO DATA", x0 + chAreaW / 2, top + barH / 2);
    } else if (f && !f.sig) {
      ctx.textAlign = "center";
      ctx.font = "600 15px system-ui, sans-serif";
      ctx.fillStyle = C.red;
      ctx.fillText("NO AUDIO", x0 + chAreaW / 2, top + barH / 2);
    }
  });
  return <canvas ref={ref} className="am-canvas" onDoubleClick={p.onReset} />;
}

// ---------------------------------------------------------------- goniometer

/** Stereo vector display (M up, S across), phosphor decay, auto gain. */
export function Goniometer({ store, agc }: { store: MeterStore; agc: boolean }) {
  const gain = useRef(1);
  /** Correlation of the shown channels (any pair), smoothed. */
  const corr = useRef<number | null>(null);
  const ref = useCanvas((ctx, w, h, now) => {
    const size = Math.min(w, h);
    const cx = w / 2;
    const cy = h / 2;
    const r = size / 2 - 14;
    // Phosphor: fade what is there.
    ctx.fillStyle = "rgba(11,12,14,0.22)";
    ctx.fillRect(0, 0, w, h);
    // Graticule.
    ctx.strokeStyle = C.grid;
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.arc(cx, cy, r, 0, Math.PI * 2);
    ctx.moveTo(cx, cy - r);
    ctx.lineTo(cx, cy + r);
    ctx.moveTo(cx - r, cy);
    ctx.lineTo(cx + r, cy);
    const d = r * Math.SQRT1_2;
    ctx.moveTo(cx - d, cy - d);
    ctx.lineTo(cx + d, cy + d);
    ctx.moveTo(cx + d, cy - d);
    ctx.lineTo(cx - d, cy + d);
    ctx.stroke();
    ctx.fillStyle = C.text;
    ctx.font = "11px system-ui, sans-serif";
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.fillText("M", cx, cy - r - 7);
    ctx.fillText("L", cx - d - 8, cy - d - 6);
    ctx.fillText("R", cx + d + 8, cy - d - 6);
    ctx.fillText("−S", cx - r - 8, cy);
    ctx.fillText("+S", cx + r + 8, cy);

    const sets = store.gonio.splice(0);
    if (!sets.length || now - store.lastFrameAt > 1000) {
      if (now - store.lastFrameAt > 1000) corr.current = null;
      drawCorr(ctx, w, h, corr.current);
      return;
    }
    let peak = 0;
    let lr = 0;
    let ll = 0;
    let rr = 0;
    for (const g of sets) {
      for (let i = 0; i < g.length; i++) peak = Math.max(peak, Math.abs(g[i]));
      for (let i = 0; i + 1 < g.length; i += 2) {
        lr += g[i] * g[i + 1];
        ll += g[i] * g[i];
        rr += g[i + 1] * g[i + 1];
      }
    }
    const n = sets.reduce((a, g) => a + g.length / 2, 0);
    // Below about -80 dBFS on either side: no reading.
    if (n && ll / n > 1 && rr / n > 1) {
      const c = lr / Math.sqrt(ll * rr);
      corr.current = corr.current == null ? c : corr.current + (c - corr.current) * 0.2;
    } else {
      corr.current = null;
    }
    drawCorr(ctx, w, h, corr.current);
    const pk = peak / 32768;
    if (agc) {
      // Fast up, slow down; never more than +40 dB.
      const want = pk > 1e-4 ? 0.8 / pk : 100;
      gain.current = want < gain.current ? want : gain.current + (want - gain.current) * 0.05;
      gain.current = Math.min(100, Math.max(1, gain.current));
    } else {
      gain.current = 1;
    }
    const k = (gain.current * r) / 32768;
    ctx.fillStyle = "rgba(120,255,150,0.85)";
    for (const g of sets) {
      for (let i = 0; i + 1 < g.length; i += 2) {
        const l = g[i];
        const rr = g[i + 1];
        const m = ((l + rr) * Math.SQRT1_2) * k;
        const s = ((rr - l) * Math.SQRT1_2) * k;
        const x = cx + Math.max(-r, Math.min(r, s));
        const y = cy - Math.max(-r, Math.min(r, m));
        ctx.fillRect(x - 0.75, y - 0.75, 1.5, 1.5);
      }
    }
    if (agc && gain.current > 1.05) {
      ctx.fillStyle = C.text;
      ctx.textAlign = "right";
      ctx.fillText(`AGC +${(20 * Math.log10(gain.current)).toFixed(0)} dB`, w - 4, h - 8);
    }
  });
  return <canvas ref={ref} className="am-canvas" />;
}

/** Correlation bar along the bottom of the goniometer (−1 … +1). */
function drawCorr(ctx: CanvasRenderingContext2D, w: number, h: number, c: number | null) {
  const bw = Math.min(w - 90, 220);
  const x0 = (w - bw) / 2;
  const y = h - 10;
  ctx.fillStyle = "#2a0f0d";
  ctx.fillRect(x0, y - 3, bw / 2, 6);
  ctx.fillStyle = "#0f1f13";
  ctx.fillRect(x0 + bw / 2, y - 3, bw / 2, 6);
  ctx.fillStyle = "#6b7178";
  ctx.fillRect(x0 + bw / 2 - 0.5, y - 5, 1, 10);
  ctx.font = "11px system-ui, sans-serif";
  ctx.textBaseline = "middle";
  ctx.textAlign = "right";
  ctx.fillStyle = C.text;
  ctx.fillText("−1", x0 - 4, y);
  ctx.textAlign = "left";
  ctx.fillText("+1", x0 + bw + 4, y);
  if (c == null) return;
  const v = Math.max(-1, Math.min(1, c));
  ctx.fillStyle = v < 0 ? C.red : v < 0.3 ? C.yellow : C.green;
  ctx.fillRect(x0 + ((v + 1) / 2) * bw - 3, y - 6, 6, 12);
  ctx.textAlign = "left";
  ctx.fillStyle = C.textHi;
  ctx.fillText(v.toFixed(2).replace("-", "−"), x0 + bw + 22, y);
}

// ---------------------------------------------------------------- loudness chart

export interface ChartProps {
  store: MeterStore;
  std: LoudnessStandard;
  lscale: LoudnessScale;
  relative: boolean;
  windowMin: number;
}

/** Short-term (area) and momentary (line) loudness over time, with I. */
export function LoudnessChart(p: ChartProps) {
  const ref = useCanvas((ctx, w, h) => {
    const { store, std, lscale, windowMin } = p;
    ctx.fillStyle = C.bg;
    ctx.fillRect(0, 0, w, h);
    const left = 36;
    const right = w - 6;
    const top = 6;
    const bottom = h - 18;
    const pw = right - left;
    const ph = bottom - top;
    const y = (lufs: number) => {
      const lu = Math.max(lscale.min, Math.min(lscale.max, lufs - std.target));
      return bottom - ((lu - lscale.min) / (lscale.max - lscale.min)) * ph;
    };
    // Tolerance band and grid.
    ctx.fillStyle = "rgba(60,207,90,0.12)";
    ctx.fillRect(left, y(std.target + std.tol), pw, y(std.target - std.tol) - y(std.target + std.tol));
    ctx.font = "11px system-ui, sans-serif";
    ctx.textBaseline = "middle";
    ctx.textAlign = "right";
    for (const m of lscale.marks) {
      const yy = y(m + std.target);
      ctx.strokeStyle = m === 0 ? "#5a5f66" : C.grid;
      ctx.beginPath();
      ctx.moveTo(left, yy + 0.5);
      ctx.lineTo(right, yy + 0.5);
      ctx.stroke();
      ctx.fillStyle = m === 0 ? C.textHi : C.text;
      ctx.fillText(p.relative ? fmt(m) : String(m + std.target).replace("-", "−"), left - 4, yy);
    }
    const nowT = Date.now();
    const span = windowMin * 60_000;
    const t0 = nowT - span;
    const x = (t: number) => left + ((t - t0) / span) * pw;
    // Time grid.
    const step = windowMin <= 1 ? 10_000 : windowMin <= 5 ? 60_000 : windowMin <= 15 ? 120_000 : 600_000;
    ctx.textAlign = "center";
    for (let t = Math.ceil(t0 / step) * step; t <= nowT; t += step) {
      const xx = x(t);
      ctx.strokeStyle = C.grid;
      ctx.beginPath();
      ctx.moveTo(xx + 0.5, top);
      ctx.lineTo(xx + 0.5, bottom);
      ctx.stroke();
      const d = new Date(t);
      ctx.fillStyle = C.text;
      ctx.fillText(
        d.toLocaleTimeString("sv-SE", { hour: "2-digit", minute: "2-digit", second: windowMin <= 1 ? "2-digit" : undefined }),
        xx,
        bottom + 10,
      );
    }
    const pts = store.hist;
    let i0 = pts.length;
    while (i0 > 0 && pts[i0 - 1].t >= t0) i0--;
    const vis = pts.slice(Math.max(0, i0 - 1));
    if (vis.length < 2) return;
    // Short-term: filled area, coloured by zone.
    ctx.save();
    ctx.beginPath();
    ctx.rect(left, top, pw, ph);
    ctx.clip();
    const zones: [number, number, string][] = [
      [-Infinity, std.target - std.tol, "rgba(61,156,240,0.55)"],
      [std.target - std.tol, std.target + std.tol, "rgba(60,207,90,0.6)"],
      [std.target + std.tol, Infinity, "rgba(255,65,54,0.65)"],
    ];
    for (const [lo, hi, col] of zones) {
      ctx.save();
      const yHi = hi === Infinity ? top : y(hi);
      const yLo = lo === -Infinity ? bottom : y(lo);
      ctx.beginPath();
      ctx.rect(left, yHi, pw, yLo - yHi);
      ctx.clip();
      ctx.fillStyle = col;
      ctx.beginPath();
      let open = false;
      let lastX = left;
      for (const pt of vis) {
        if (pt.s == null) {
          if (open) {
            ctx.lineTo(lastX, bottom);
            ctx.closePath();
            open = false;
          }
          continue;
        }
        const xx = x(pt.t);
        if (!open) {
          ctx.moveTo(xx, bottom);
          open = true;
        }
        ctx.lineTo(xx, y(pt.s));
        lastX = xx;
      }
      if (open) {
        ctx.lineTo(lastX, bottom);
        ctx.closePath();
      }
      ctx.fill();
      ctx.restore();
    }
    // Momentary: thin line.
    ctx.strokeStyle = "rgba(232,234,237,0.7)";
    ctx.lineWidth = 1;
    ctx.beginPath();
    let pen = false;
    for (const pt of vis) {
      if (pt.m == null) {
        pen = false;
        continue;
      }
      const xx = x(pt.t);
      if (pen) ctx.lineTo(xx, y(pt.m));
      else ctx.moveTo(xx, y(pt.m));
      pen = true;
    }
    ctx.stroke();
    // Integrated.
    ctx.strokeStyle = C.yellow;
    ctx.lineWidth = 2;
    ctx.beginPath();
    pen = false;
    for (const pt of vis) {
      if (pt.i == null) {
        pen = false;
        continue;
      }
      const xx = x(pt.t);
      if (pen) ctx.lineTo(xx, y(pt.i));
      else ctx.moveTo(xx, y(pt.i));
      pen = true;
    }
    ctx.stroke();
    ctx.restore();
  });
  return <canvas ref={ref} className="am-canvas" />;
}
