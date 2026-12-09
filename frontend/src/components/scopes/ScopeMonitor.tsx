"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import { fetchSt2110, fetchSt2110Outputs } from "@/lib/api";

/**
 * Shading scopes for one ST 2110 input: waveform (luma, YCbCr or RGB
 * parade) and vectorscope with BT.709 targets. The engine renders the
 * traces (`/api/scope/ws`); this page draws them with the graticule.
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

/** Draw a trace image with gain (repeated additive draws) and an optional tint. */
function drawTrace(
  ctx: CanvasRenderingContext2D,
  img: ImageBitmap,
  sx: number,
  sy: number,
  sw: number,
  sh: number,
  dx: number,
  dy: number,
  dw: number,
  dh: number,
  gain: number,
  tint: string | null,
) {
  ctx.save();
  ctx.beginPath();
  ctx.rect(dx, dy, dw, dh);
  ctx.clip();
  ctx.imageSmoothingEnabled = true;
  ctx.globalCompositeOperation = "lighter";
  for (let i = 0; i < gain; i++) ctx.drawImage(img, sx, sy, sw, sh, dx, dy, dw, dh);
  if (tint) {
    ctx.globalCompositeOperation = "multiply";
    ctx.fillStyle = tint;
    ctx.fillRect(dx, dy, dw, dh);
  }
  ctx.restore();
}

function Waveform({ img, mode, units, gain }: { img: React.RefObject<ImageBitmap | null>; mode: Mode; units: "pct" | "mv"; gain: number }) {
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
    if (bmp) {
      if (mode === "rgb") {
        // One grayscale map; R / G / B panels are its thirds.
        const tints = ["#ff5a50", "#5aff78", "#5a9cff"];
        for (let k = 0; k < 3; k++) {
          const sw = bmp.width / 3;
          drawTrace(ctx, bmp, k * sw, 0, sw, bmp.height, left + (pw * k) / 3, top, pw / 3, ph, gain, tints[k]);
        }
      } else {
        drawTrace(ctx, bmp, 0, 0, bmp.width, bmp.height, left, top, pw, ph, gain, "#7dff9a");
      }
    }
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

function Vectorscope({ img, gain, zoom }: { img: React.RefObject<ImageBitmap | null>; gain: number; zoom: number }) {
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
      const span = bmp.width / zoom;
      const s0 = (bmp.width - span) / 2;
      drawTrace(ctx, bmp, s0, s0, span, span, x0, y0, size, size, gain, "#7dff9a");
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
  const wfm = useRef<ImageBitmap | null>(null);
  const vec = useRef<ImageBitmap | null>(null);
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
              lastAt.current = performance.now();
            }
          } catch {
            /* ignore */
          }
          return;
        }
        const buf = new Uint8Array(ev.data as ArrayBuffer);
        const tag = buf[0];
        createImageBitmap(new Blob([buf.subarray(1)], { type: "image/png" }))
          .then((bmp) => {
            const slot = tag === 1 ? wfm : vec;
            slot.current?.close();
            slot.current = bmp;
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
            <Waveform img={wfm} mode={meta?.mode ?? cfg.mode} units={cfg.units} gain={cfg.gain} />
          </section>
        ) : null}
        {cfg.layout !== "wfm" ? (
          <section className="sc-panel sc-vec">
            <Vectorscope img={vec} gain={cfg.gain} zoom={cfg.vzoom} />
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
