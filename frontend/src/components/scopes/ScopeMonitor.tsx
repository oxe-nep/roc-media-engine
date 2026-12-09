"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import { fetchSt2110, fetchSt2110Outputs } from "@/lib/api";

/**
 * Shading scopes for one ST 2110 input: waveform (luma, YCbCr or RGB
 * parade) and vectorscope with BT.709 targets. The engine counts hits
 * (`/api/scope/ws`: 4-bit levels, deflated); this page colours every trace
 * pixel itself and draws the graticule.
 */

type Mode = "luma" | "ycbcr" | "rgb";

interface Levels {
  y_min: number;
  y_max: number;
  y_over: number;
  y_under: number;
  rgb_out: number;
}

interface Meta {
  format: string;
  levels: Levels;
  mode: Mode;
}

interface InputChoice {
  input: number;
  name: string;
}

interface Settings {
  input: number | null;
  mode: Mode;
  units: "pct" | "mv";
  gain: number;
  vzoom: number;
  layout: "both" | "wfm" | "vec";
}

const DEFAULTS: Settings = { input: null, mode: "luma", units: "pct", gain: 1, vzoom: 1, layout: "both" };
const KEY = "roc-scopes";

function loadSettings(): Settings {
  let s = DEFAULTS;
  try {
    s = { ...DEFAULTS, ...JSON.parse(localStorage.getItem(KEY) ?? "{}") };
  } catch {
    /* defaults */
  }
  const q = new URLSearchParams(window.location.search).get("input");
  if (q && /^\d+$/.test(q)) s = { ...s, input: Number(q) };
  return s;
}

/** 10-bit code of a luma-scale percentage (0 % = 64, 100 % = 940). */
const codeOf = (pct: number) => 64 + (pct / 100) * 876;

/** BT.709 colour bar targets: [label, R, G, B]. */
const BARS: [string, number, number, number][] = [
  ["R", 1, 0, 0],
  ["Mg", 1, 0, 1],
  ["B", 0, 0, 1],
  ["Cy", 0, 1, 1],
  ["G", 0, 1, 0],
  ["Yl", 1, 1, 0],
];

function cbcr(r: number, g: number, b: number): [number, number] {
  const y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
  return [512 + 896 * ((b - y) / 1.8556), 512 + 896 * ((r - y) / 1.5748)];
}

type Draw = (ctx: CanvasRenderingContext2D, w: number, h: number) => void;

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
    const loop = () => {
      const ctx = c.getContext("2d");
      if (ctx && w > 0 && h > 0) {
        ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
        drawRef.current(ctx, w, h);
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

const GRID = "rgba(200,170,90,0.45)";
const GRID_DIM = "rgba(200,170,90,0.2)";
const LABEL = "rgba(220,200,140,0.9)";

/** A decoded trace, painted at its own size; drawn scaled. */
interface Trace {
  canvas: HTMLCanvasElement;
  w: number;
  h: number;
}

type Rgb = [number, number, number];
const GREEN: Rgb = [110, 255, 140];
const PARADE_RGB: Rgb[] = [
  [255, 80, 70],
  [80, 255, 110],
  [90, 150, 255],
];

/** Level 0–15 → pixel (ABGR), phosphor colour going white-hot at the top; gain lifts faint hits. */
function lut([r, g, b]: Rgb, gain: number): Uint32Array {
  const t = new Uint32Array(16);
  for (let l = 1; l < 16; l++) {
    const v = 1 - Math.pow(1 - l / 15, gain);
    const hot = Math.max(0, (v - 0.75) / 0.25) * 0.55;
    const c = (x: number) => Math.min(255, Math.round(x * v * (1 - hot) + 255 * hot * v));
    t[l] = (255 << 24) | (c(b) << 16) | (c(g) << 8) | c(r);
  }
  return t;
}

async function inflate(data: Uint8Array): Promise<Uint8Array> {
  const s = new Blob([data as BlobPart]).stream().pipeThrough(new DecompressionStream("deflate"));
  return new Uint8Array(await new Response(s).arrayBuffer());
}

/** Paint packed levels (two per byte) into `old` (or a new canvas); `colours` split the width evenly. */
function paint(packed: Uint8Array, w: number, h: number, colours: Rgb[], gain: number, old: Trace | null): Trace {
  const canvas = old && old.w === w && old.h === h ? old.canvas : document.createElement("canvas");
  canvas.width = w;
  canvas.height = h;
  const img = new ImageData(w, h);
  const px = new Uint32Array(img.data.buffer);
  const luts = colours.map((c) => lut(c, gain));
  const band = w / luts.length;
  const colLut: Uint32Array[] = [];
  for (let x = 0; x < w; x++) colLut.push(luts[Math.min(luts.length - 1, Math.floor(x / band))]);
  const n = Math.min(packed.length * 2, w * h);
  for (let i = 0; i < n; i += 2) {
    const v = packed[i >> 1];
    if (v === 0) continue;
    const x = i % w;
    px[i] = colLut[x][v >> 4];
    px[i + 1] = colLut[x + 1][v & 15];
  }
  canvas.getContext("2d")?.putImageData(img, 0, 0);
  return { canvas, w, h };
}

/** Draw a trace (black = nothing) additively into the panel. */
function drawTrace(ctx: CanvasRenderingContext2D, t: Trace, sx: number, sy: number, sw: number, sh: number, dx: number, dy: number, dw: number, dh: number) {
  ctx.save();
  ctx.imageSmoothingEnabled = true;
  ctx.imageSmoothingQuality = "high";
  ctx.globalCompositeOperation = "lighter";
  ctx.drawImage(t.canvas, sx, sy, sw, sh, dx, dy, dw, dh);
  ctx.restore();
}

function Waveform({ img, mode, units }: { img: React.RefObject<Trace | null>; mode: Mode; units: "pct" | "mv" }) {
  const ref = useCanvas((ctx, w, h) => {
    ctx.fillStyle = "#050607";
    ctx.fillRect(0, 0, w, h);
    const left = 44;
    const top = 8;
    const pw = w - left - 8;
    const ph = h - top - 18;
    // Plot −7 % … 109 % of the code range over the panel (full 0–1023 image).
    const yOf = (code: number) => top + (1 - code / 1023) * ph;
    const bmp = img.current;
    if (bmp) drawTrace(ctx, bmp, 0, 0, bmp.w, bmp.h, left, top, pw, ph);
    ctx.font = "11px system-ui, sans-serif";
    ctx.textBaseline = "middle";
    ctx.textAlign = "right";
    const marks = units === "pct" ? [0, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100] : [0, 100, 200, 300, 400, 500, 600, 700];
    for (const m of marks) {
      const pct = units === "pct" ? m : (m / 700) * 100;
      const y = yOf(codeOf(pct));
      const major = units === "pct" ? m % 50 === 0 : m % 350 === 0;
      ctx.strokeStyle = major ? GRID : GRID_DIM;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(left, Math.round(y) + 0.5);
      ctx.lineTo(left + pw, Math.round(y) + 0.5);
      ctx.stroke();
      ctx.fillStyle = LABEL;
      ctx.fillText(units === "pct" ? `${m}` : `${m}`, left - 6, y);
    }
    // Legal limits: −7 % and 109 %.
    ctx.setLineDash([4, 4]);
    ctx.strokeStyle = "rgba(255,90,70,0.6)";
    for (const pct of [-7.3, 109]) {
      const y = yOf(codeOf(pct));
      ctx.beginPath();
      ctx.moveTo(left, Math.round(y) + 0.5);
      ctx.lineTo(left + pw, Math.round(y) + 0.5);
      ctx.stroke();
    }
    ctx.setLineDash([]);
    ctx.textAlign = "left";
    ctx.fillStyle = LABEL;
    ctx.fillText(units === "pct" ? "%" : "mV", 4, top + 4);
    if (mode !== "luma") {
      const labels = mode === "rgb" ? ["R", "G", "B"] : ["Y", "Cb", "Cr"];
      for (let k = 0; k < 3; k++) {
        const x = left + (pw * k) / 3;
        if (k) {
          ctx.strokeStyle = GRID;
          ctx.beginPath();
          ctx.moveTo(Math.round(x) + 0.5, top);
          ctx.lineTo(Math.round(x) + 0.5, top + ph);
          ctx.stroke();
        }
        ctx.textAlign = "center";
        ctx.fillText(labels[k], x + pw / 6, top + ph + 10);
      }
    }
    if (!bmp) {
      ctx.textAlign = "center";
      ctx.fillStyle = "#8a9097";
      ctx.fillText("Waiting for picture…", left + pw / 2, top + ph / 2);
    }
  });
  return <canvas ref={ref} className="sc-canvas" />;
}

function Vectorscope({ img, zoom }: { img: React.RefObject<Trace | null>; zoom: number }) {
  const ref = useCanvas((ctx, w, h) => {
    ctx.fillStyle = "#050607";
    ctx.fillRect(0, 0, w, h);
    const size = Math.min(w, h) - 16;
    const x0 = (w - size) / 2;
    const y0 = (h - size) / 2;
    // Code → canvas, zoomed around the centre (512, 512).
    const px = (cb: number) => x0 + ((cb - 512) * zoom + 512) / 1023 * size;
    const py = (cr: number) => y0 + (1 - ((cr - 512) * zoom + 512) / 1023) * size;
    const bmp = img.current;
    if (bmp) {
      const span = bmp.w / zoom;
      const s0 = (bmp.w - span) / 2;
      drawTrace(ctx, bmp, s0, s0, span, span, x0, y0, size, size);
    }
    const cx = px(512);
    const cy = py(512);
    ctx.strokeStyle = GRID;
    ctx.lineWidth = 1;
    // Axes and the 100 % saturation circle (radius to the farthest target).
    ctx.beginPath();
    ctx.moveTo(x0, cy);
    ctx.lineTo(x0 + size, cy);
    ctx.moveTo(cx, y0);
    ctx.lineTo(cx, y0 + size);
    ctx.stroke();
    // Skin-tone line (≈ 123° from +Cb).
    const a = (123 * Math.PI) / 180;
    ctx.strokeStyle = "rgba(255,200,150,0.55)";
    ctx.beginPath();
    ctx.moveTo(cx, cy);
    ctx.lineTo(cx + Math.cos(a) * size * 0.48, cy - Math.sin(a) * size * 0.48);
    ctx.stroke();
    ctx.font = "11px system-ui, sans-serif";
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    for (const [label, r, g, b] of BARS) {
      for (const level of [0.75, 1]) {
        const [cb, cr] = cbcr(r * level, g * level, b * level);
        const x = px(cb);
        const y = py(cr);
        ctx.strokeStyle = level === 1 ? GRID : "rgba(200,170,90,0.85)";
        const s = level === 1 ? 5 : 8;
        ctx.strokeRect(x - s / 2, y - s / 2, s, s);
        if (level === 1) {
          ctx.fillStyle = LABEL;
          const dx = x - cx;
          const dy = y - cy;
          const d = Math.hypot(dx, dy) || 1;
          ctx.fillText(label, x + (dx / d) * 14, y + (dy / d) * 14);
        }
      }
    }
    ctx.textAlign = "left";
    ctx.fillStyle = LABEL;
    ctx.fillText(zoom > 1 ? `×${zoom}` : "75 % □ / 100 % ▫", 6, 12);
  });
  return <canvas ref={ref} className="sc-canvas" />;
}

export default function ScopeMonitor() {
  const [cfg, setCfg] = useState<Settings>(DEFAULTS);
  const [loaded, setLoaded] = useState(false);
  const [inputs, setInputs] = useState<InputChoice[]>([]);
  const [meta, setMeta] = useState<Meta | null>(null);
  const [conn, setConn] = useState<"connecting" | "open" | "closed">("connecting");
  const wfm = useRef<Trace | null>(null);
  const vec = useRef<Trace | null>(null);
  // Read when a trace arrives (the socket outlives mode / gain changes).
  const paintCfg = useRef({ mode: DEFAULTS.mode, gain: DEFAULTS.gain });
  const seq = useRef({ issued: 0, wfm: 0, vec: 0 });
  const ws = useRef<WebSocket | null>(null);
  const lastAt = useRef(0);
  const [stale, setStale] = useState(false);

  useEffect(() => {
    // Settings live in localStorage: read once on the client.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    setCfg(loadSettings());
    setLoaded(true);
  }, []);

  const update = useCallback((p: Partial<Settings>) => {
    setCfg((c) => {
      const n = { ...c, ...p };
      localStorage.setItem(KEY, JSON.stringify(n));
      return n;
    });
  }, []);

  useEffect(() => {
    let stop = false;
    const load = async () => {
      try {
        const [st, outs] = await Promise.all([fetchSt2110(), fetchSt2110Outputs().catch(() => null)]);
        if (stop || !st) return;
        const byInput = new Map<number, string>();
        outs?.channels.forEach((c) => c.input != null && byInput.set(c.input, c.name));
        setInputs(
          st.streams
            .filter((s) => s.kind === "video")
            .map((s) => ({ input: s.device, name: byInput.get(s.device) ?? `RX ${s.device}` }))
            .sort((a, b) => a.input - b.input),
        );
      } catch {
        /* retried */
      }
    };
    load();
    const t = setInterval(load, 15000);
    return () => {
      stop = true;
      clearInterval(t);
    };
  }, []);

  const input = cfg.input ?? inputs[0]?.input ?? null;

  useEffect(() => {
    if (input == null) return;
    const u = new URL(window.location.href);
    u.searchParams.set("input", String(input));
    window.history.replaceState(null, "", u.toString());
  }, [input]);

  useEffect(() => {
    if (!loaded || input == null) return;
    let closed = false;
    let retry: ReturnType<typeof setTimeout> | undefined;
    wfm.current = null;
    vec.current = null;
    const open = () => {
      setConn("connecting");
      const proto = window.location.protocol === "https:" ? "wss" : "ws";
      const sock = new WebSocket(`${proto}://${window.location.host}/api/scope/ws?input=${input}&mode=${cfg.mode}`);
      sock.binaryType = "arraybuffer";
      ws.current = sock;
      sock.onopen = () => setConn("open");
      sock.onmessage = (ev) => {
        if (typeof ev.data === "string") {
          try {
            const m = JSON.parse(ev.data);
            if (m.t === "s") {
              setMeta(m as Meta);
              paintCfg.current.mode = (m as Meta).mode;
              lastAt.current = performance.now();
            }
          } catch {
            /* ignore */
          }
          return;
        }
        const buf = new Uint8Array(ev.data as ArrayBuffer);
        if (buf.length < 5) return;
        const isWfm = buf[0] === 1;
        const w = buf[1] | (buf[2] << 8);
        const h = buf[3] | (buf[4] << 8);
        // The mode this trace was made for: the meta just before it.
        const mode = paintCfg.current.mode;
        const n = ++seq.current.issued;
        inflate(buf.subarray(5))
          .then((packed) => {
            // Inflates finish out of order: never replace a newer trace.
            const key = isWfm ? "wfm" : "vec";
            if (n < seq.current[key]) return;
            seq.current[key] = n;
            const colours = isWfm && mode === "rgb" ? PARADE_RGB : [GREEN];
            const slot = isWfm ? wfm : vec;
            slot.current = paint(packed, w, h, colours, paintCfg.current.gain, slot.current);
          })
          .catch(() => {});
      };
      sock.onclose = () => {
        setConn("closed");
        if (!closed) retry = setTimeout(open, 1500);
      };
    };
    open();
    return () => {
      closed = true;
      clearTimeout(retry);
      ws.current?.close();
      ws.current = null;
    };
    // The mode is sent on the open socket below.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [loaded, input]);

  useEffect(() => {
    if (ws.current?.readyState === WebSocket.OPEN) ws.current.send(JSON.stringify({ cmd: "mode", mode: cfg.mode }));
  }, [cfg.mode]);

  useEffect(() => {
    paintCfg.current.gain = cfg.gain;
  }, [cfg.gain]);

  // No frames for a second: the input has no picture.
  useEffect(() => {
    const t = setInterval(() => setStale(performance.now() - lastAt.current > 1000), 500);
    return () => clearInterval(t);
  }, []);

  const lv = meta?.levels;

  return (
    <div className="sc-root">
      <header className="sc-bar">
        <select className="sc-sel sc-input" value={input ?? ""} onChange={(e) => update({ input: Number(e.target.value) })}>
          {inputs.length === 0 ? <option value="">No video inputs</option> : null}
          {inputs.map((i) => (
            <option key={i.input} value={i.input}>
              {i.input}: {i.name}
            </option>
          ))}
        </select>
        <span className="sc-seg">
          {(
            [
              ["luma", "Luma"],
              ["ycbcr", "YCbCr"],
              ["rgb", "RGB"],
            ] as [Mode, string][]
          ).map(([m, l]) => (
            <button key={m} className={cfg.mode === m ? "on" : ""} onClick={() => update({ mode: m })}>
              {l}
            </button>
          ))}
        </span>
        <span className="sc-seg">
          {(
            [
              ["both", "Both"],
              ["wfm", "WFM"],
              ["vec", "Vector"],
            ] as [Settings["layout"], string][]
          ).map(([m, l]) => (
            <button key={m} className={cfg.layout === m ? "on" : ""} onClick={() => update({ layout: m })}>
              {l}
            </button>
          ))}
        </span>
        <span className="sc-seg" title="Trace intensity">
          {[1, 2, 3, 4].map((g) => (
            <button key={g} className={cfg.gain === g ? "on" : ""} onClick={() => update({ gain: g })}>
              ☀{g}
            </button>
          ))}
        </span>
        <span className="sc-seg" title="Vectorscope zoom">
          {[1, 2, 5].map((z) => (
            <button key={z} className={cfg.vzoom === z ? "on" : ""} onClick={() => update({ vzoom: z })}>
              ×{z}
            </button>
          ))}
        </span>
        <span className="sc-seg">
          <button className={cfg.units === "pct" ? "on" : ""} onClick={() => update({ units: "pct" })}>
            %
          </button>
          <button className={cfg.units === "mv" ? "on" : ""} onClick={() => update({ units: "mv" })}>
            mV
          </button>
        </span>
        <span className={`sc-conn ${conn}`}>
          {conn !== "open" ? "Connecting…" : stale ? "No picture" : meta?.format ?? ""}
        </span>
      </header>
      <main className={`sc-body ${cfg.layout}`}>
        {cfg.layout !== "vec" ? (
          <section className="sc-panel sc-wfm">
            <Waveform img={wfm} mode={meta?.mode ?? cfg.mode} units={cfg.units} />
          </section>
        ) : null}
        {cfg.layout !== "wfm" ? (
          <section className="sc-panel sc-vec">
            <Vectorscope img={vec} zoom={cfg.vzoom} />
          </section>
        ) : null}
        <section className="sc-panel sc-levels">
          <Level label="Y max" v={lv?.y_max} unit="%" warn={lv != null && lv.y_max > 100.5} />
          <Level label="Y min" v={lv?.y_min} unit="%" warn={lv != null && lv.y_min < -0.5} />
          <Level label="Above 100 %" v={lv?.y_over} unit="% px" warn={lv != null && lv.y_over > 0.1} digits={2} />
          <Level label="Below 0 %" v={lv?.y_under} unit="% px" warn={lv != null && lv.y_under > 0.1} digits={2} />
          <Level label="RGB gamut" v={lv?.rgb_out} unit="% px out" warn={lv != null && lv.rgb_out > 0.1} digits={2} />
        </section>
      </main>
    </div>
  );
}

function Level({ label, v, unit, warn, digits = 1 }: { label: string; v: number | undefined; unit: string; warn: boolean; digits?: number }) {
  return (
    <div className={`sc-level ${warn ? "warn" : ""}`}>
      <span className="sc-level-label">{label}</span>
      <span className="sc-level-val">{v == null ? "—" : v.toFixed(digits)}</span>
      <span className="sc-level-unit">{unit}</span>
    </div>
  );
}
