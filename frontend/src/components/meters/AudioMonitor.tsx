"use client";

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { fetchSt2110, fetchSt2110Outputs } from "@/lib/api";
import { Bargraph, Goniometer, LoudnessChart } from "./canvases";
import {
  LOUDNESS_SCALES,
  PEAK_SCALES,
  STANDARDS,
  fmtDb,
  fmtDur,
  loudColour,
  type LoudnessScale,
  type LoudnessStandard,
} from "./scales";
import { MeterStore, programChannels, programLabel, programOptions, type MeterFrame, type Program } from "./store";

/**
 * Audio monitor for one ST 2110 input, laid out for an iPad: 16 bar graphs
 * with hold / max / over, program loudness (EBU R128: M, S, I, LRA, max TP)
 * as bars, numbers, a needle instrument and a chart, plus goniometer and
 * correlation. Levels are measured in the engine (`/api/meter/ws`).
 */

interface InputChoice {
  input: number;
  name: string;
  format: string;
}

interface Settings {
  input: number | null;
  scale: string;
  std: string;
  lscale: string;
  relative: boolean;
  holdMs: number;
  chartMin: number;
  /** Stereo image channels, 0-based. */
  gonioL: number;
  gonioR: number;
  agc: boolean;
  needle: "s" | "m";
}

const DEFAULTS: Settings = {
  input: null,
  scale: "dbtp",
  std: "r128",
  lscale: "ebu9",
  relative: false,
  holdMs: 2000,
  chartMin: 5,
  gonioL: 0,
  gonioR: 1,
  agc: true,
  needle: "s",
};

const KEY = "roc-audio-monitor";

function loadSettings(): Settings {
  if (typeof window === "undefined") return DEFAULTS;
  let s: Settings = DEFAULTS;
  try {
    s = { ...DEFAULTS, ...JSON.parse(localStorage.getItem(KEY) ?? "{}") };
  } catch {
    /* defaults */
  }
  // ?input=N wins (bookmarks per iPad).
  const q = new URLSearchParams(window.location.search).get("input");
  if (q && /^\d+$/.test(q)) s = { ...s, input: Number(q) };
  return s;
}

type Conn = "connecting" | "open" | "closed";

export default function AudioMonitor() {
  const [cfg, setCfg] = useState<Settings>(DEFAULTS);
  const [loaded, setLoaded] = useState(false);
  const [inputs, setInputs] = useState<InputChoice[]>([]);
  const [frame, setFrame] = useState<MeterFrame | null>(null);
  const [conn, setConn] = useState<Conn>("connecting");
  const [menu, setMenu] = useState(false);
  const store = useRef(new MeterStore());
  const ws = useRef<WebSocket | null>(null);
  const uiTick = useRef(0);

  const scale = PEAK_SCALES.find((s) => s.id === cfg.scale) ?? PEAK_SCALES[0];
  const std = STANDARDS.find((s) => s.id === cfg.std) ?? STANDARDS[0];
  const lscale = LOUDNESS_SCALES.find((s) => s.id === cfg.lscale) ?? LOUDNESS_SCALES[0];
  const scaleRef = useRef(scale);
  useEffect(() => {
    scaleRef.current = scale;
  }, [scale]);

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

  // Inputs with audio, named after their channels.
  useEffect(() => {
    let stop = false;
    const load = async () => {
      try {
        const [st, outs] = await Promise.all([fetchSt2110(), fetchSt2110Outputs().catch(() => null)]);
        if (stop || !st) return;
        const names = new Map<number, string>();
        outs?.channels.forEach((c) => c.input != null && names.set(c.input, c.name));
        const list = st.streams
          .filter((s) => s.kind === "audio")
          .map((s) => ({ input: s.device, name: names.get(s.device) ?? `RX ${s.device}`, format: s.format }))
          .sort((a, b) => a.input - b.input);
        setInputs(list);
      } catch {
        /* retried below */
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

  // Keep the URL in step so the page can be bookmarked per input.
  useEffect(() => {
    if (input == null) return;
    const u = new URL(window.location.href);
    u.searchParams.set("input", String(input));
    window.history.replaceState(null, "", u.toString());
  }, [input]);

  // The meter socket; reconnects.
  useEffect(() => {
    if (!loaded || input == null) return;
    let closed = false;
    let retry: ReturnType<typeof setTimeout> | undefined;
    store.current = new MeterStore();
    const open = () => {
      setConn("connecting");
      const proto = window.location.protocol === "https:" ? "wss" : "ws";
      const sock = new WebSocket(`${proto}://${window.location.host}/api/meter/ws?input=${input}`);
      ws.current = sock;
      sock.onopen = () => {
        setConn("open");
        sock.send(JSON.stringify({ cmd: "gonio", l: cfg.gonioL, r: cfg.gonioR }));
      };
      sock.onmessage = (ev) => {
        try {
          const f = JSON.parse(ev.data) as MeterFrame;
          if (f.t !== "m") return;
          store.current.feed(f, scaleRef.current);
          // Canvases read the store every frame; the numbers need ~12/s.
          if (++uiTick.current % 4 === 0 || !f.sig) setFrame(f);
        } catch {
          /* ignore */
        }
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
    // The stereo image channels are sent on their own below.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [loaded, input]);

  const send = useCallback((m: object) => {
    if (ws.current?.readyState === WebSocket.OPEN) ws.current.send(JSON.stringify(m));
  }, []);

  useEffect(() => {
    send({ cmd: "gonio", l: cfg.gonioL, r: cfg.gonioR });
  }, [cfg.gonioL, cfg.gonioR, send]);

  const prog: Program = frame?.prog ?? { layout: "stereo", first: 0 };
  const progCh = useMemo(() => programChannels(prog), [prog]);
  const progOpts = programOptions(frame?.ch ?? 16);
  const cur = inputs.find((i) => i.input === input);

  const setProgram = (v: string) => {
    const [layout, first] = v.split(":");
    send({ cmd: "program", layout, first: Number(first) });
    store.current.clearHistory();
  };
  const resetAll = () => {
    send({ cmd: "reset" });
    store.current.resetPeaks();
    store.current.clearHistory();
  };

  const rel = (v: number | null | undefined) => (v == null ? null : cfg.relative ? v - std.target : v);
  const unit = cfg.relative ? "LU" : std.unit;
  const f = frame;
  const live = conn === "open" && f?.sig;

  return (
    <div className="am-root">
      <header className="am-bar">
        <select className="am-sel am-input" value={input ?? ""} onChange={(e) => update({ input: Number(e.target.value) })}>
          {inputs.length === 0 ? <option value="">No audio inputs</option> : null}
          {inputs.map((i) => (
            <option key={i.input} value={i.input}>
              {i.input}: {i.name}
            </option>
          ))}
        </select>
        <select className="am-sel" value={`${prog.layout}:${prog.first}`} onChange={(e) => setProgram(e.target.value)}>
          {progOpts.map((p) => (
            <option key={`${p.layout}:${p.first}`} value={`${p.layout}:${p.first}`}>
              {programLabel(p)}
            </option>
          ))}
        </select>
        <div className="am-integ">
          <button
            className={`am-btn ${f?.run ? "on" : ""}`}
            onClick={() => send({ cmd: f?.run ? "stop" : "start" })}
            title={f?.run ? "Pause integration" : "Start integration"}
          >
            <i className={`fas ${f?.run ? "fa-pause" : "fa-play"}`} />
          </button>
          <button className="am-btn" onClick={resetAll} title="Reset loudness, maxima and peaks">
            <i className="fas fa-rotate-left" />
          </button>
          <span className={`am-time ${f?.run ? "" : "paused"}`}>{fmtDur(f?.dur ?? 0)}</span>
        </div>
        <span className="am-std">{std.label}</span>
        <span className={`am-conn ${conn} ${live ? "live" : ""}`} title={conn}>
          {conn !== "open" ? "Connecting…" : f && !f.sig ? "No audio" : cur?.format ?? ""}
          {f?.drop ? ` · ${f.drop} dropped` : ""}
        </span>
        <button className="am-btn" onClick={() => setMenu((m) => !m)} title="Settings">
          <i className="fas fa-sliders" />
        </button>
        <button
          className="am-btn"
          title="Full screen"
          onClick={() => {
            const d = document.documentElement as HTMLElement & { webkitRequestFullscreen?: () => void };
            if (document.fullscreenElement) document.exitFullscreen();
            else if (d.requestFullscreen) d.requestFullscreen();
            else d.webkitRequestFullscreen?.();
          }}
        >
          <i className="fas fa-expand" />
        </button>
      </header>

      {menu ? <SettingsMenu cfg={cfg} update={update} onClose={() => setMenu(false)} /> : null}

      <main className="am-body">
        <section className="am-panel am-bars">
          <Bargraph
            store={store.current}
            scale={scale}
            holdMs={cfg.holdMs < 0 ? Infinity : cfg.holdMs}
            program={progCh}
            std={std}
            lscale={lscale}
            relative={cfg.relative}
            onReset={() => store.current.resetPeaks()}
          />
        </section>

        <section className="am-panel am-loud">
          <div className="am-loud-main">
            <div className="am-big" style={{ color: loudColour(f?.i == null ? null : f.i - std.target, std) }}>
              <span className="am-big-label">I</span>
              <span className="am-big-val">{fmtDb(rel(f?.i))}</span>
              <span className="am-big-unit">{unit}</span>
            </div>
            <div className="am-nums">
              <Num label="M" v={rel(f?.m)} unit={unit} colour={loudColour(f?.m == null ? null : f.m - std.target, std)} />
              <Num label="S" v={rel(f?.s)} unit={unit} colour={loudColour(f?.s == null ? null : f.s - std.target, std)} />
              <Num label="LRA" v={f?.lra} unit="LU" />
              <Num
                label="TP max"
                v={f?.tp_max}
                unit="dBTP"
                colour={f?.tp_max != null && f.tp_max > std.tpMax ? "var(--am-red)" : undefined}
              />
              <Num label="M max" v={rel(f?.m_max)} unit={unit} />
              <Num label="S max" v={rel(f?.s_max)} unit={unit} />
            </div>
          </div>
          <Needle
            value={cfg.needle === "s" ? f?.s : f?.m}
            integrated={f?.i}
            std={std}
            lscale={lscale}
            label={cfg.needle === "s" ? "S" : "M"}
            relative={cfg.relative}
            onToggle={() => update({ needle: cfg.needle === "s" ? "m" : "s" })}
          />
        </section>

        <section className="am-panel am-vector">
          <div className="am-gonio">
            <Goniometer store={store.current} agc={cfg.agc} />
            <div className="am-gonio-pick">
              <label>
                L
                <select value={cfg.gonioL} onChange={(e) => update({ gonioL: Number(e.target.value) })}>
                  {Array.from({ length: Math.max(2, f?.ch ?? 16) }, (_, i) => (
                    <option key={i} value={i}>
                      {i + 1}
                    </option>
                  ))}
                </select>
              </label>
              <label>
                R
                <select value={cfg.gonioR} onChange={(e) => update({ gonioR: Number(e.target.value) })}>
                  {Array.from({ length: Math.max(2, f?.ch ?? 16) }, (_, i) => (
                    <option key={i} value={i}>
                      {i + 1}
                    </option>
                  ))}
                </select>
              </label>
            </div>
          </div>
          <div className="am-corrs">
            {Array.from({ length: 8 }, (_, p) => (
              <Corr
                key={p}
                pair={p}
                v={f?.sig ? f.corr[p] : null}
                active={cfg.gonioL === p * 2 && cfg.gonioR === p * 2 + 1}
                present={p * 2 < (f?.ch ?? 16)}
                onClick={() => update({ gonioL: p * 2, gonioR: p * 2 + 1 })}
              />
            ))}
          </div>
        </section>

        <section className="am-panel am-chart">
          <div className="am-chart-head">
            <span>
              Loudness {programLabel(prog)} · S <i className="am-key s" /> M <i className="am-key m" /> I <i className="am-key i" />
            </span>
            <span className="am-seg">
              {[1, 5, 15, 60].map((m) => (
                <button key={m} className={cfg.chartMin === m ? "on" : ""} onClick={() => update({ chartMin: m })}>
                  {m < 60 ? `${m} min` : "1 h"}
                </button>
              ))}
            </span>
          </div>
          <LoudnessChart store={store.current} std={std} lscale={lscale} relative={cfg.relative} windowMin={cfg.chartMin} />
        </section>
      </main>
    </div>
  );
}

function Num({ label, v, unit, colour }: { label: string; v: number | null | undefined; unit: string; colour?: string }) {
  return (
    <div className="am-num">
      <span className="am-num-label">{label}</span>
      <span className="am-num-val" style={colour ? { color: colour } : undefined}>
        {fmtDb(v)}
      </span>
      <span className="am-num-unit">{unit}</span>
    </div>
  );
}

function Corr({
  pair,
  v,
  active,
  present,
  onClick,
}: {
  pair: number;
  v: number | null | undefined;
  active: boolean;
  present: boolean;
  onClick: () => void;
}) {
  const pos = v == null ? null : ((v + 1) / 2) * 100;
  return (
    <button className={`am-corr ${active ? "on" : ""}`} onClick={onClick} disabled={!present}>
      <span className="am-corr-label">
        {pair * 2 + 1}/{pair * 2 + 2}
      </span>
      <span className="am-corr-track">
        <i className="am-corr-mid" />
        {pos != null ? (
          <i className={`am-corr-dot ${v! < 0 ? "neg" : v! < 0.3 ? "warn" : ""}`} style={{ left: `${pos}%` }} />
        ) : null}
      </span>
      <span className="am-corr-val">{v == null ? "" : v.toFixed(2).replace("-", "−")}</span>
    </button>
  );
}

/** Analogue-style loudness instrument: the needle shows S (or M), the marker I. */
function Needle({
  value,
  integrated,
  std,
  lscale,
  label,
  relative,
  onToggle,
}: {
  value: number | null | undefined;
  integrated: number | null | undefined;
  std: LoudnessStandard;
  lscale: LoudnessScale;
  label: string;
  relative: boolean;
  onToggle: () => void;
}) {
  const A = 120; // degrees either side
  const ang = (lu: number) => ((Math.max(lscale.min, Math.min(lscale.max, lu)) - lscale.min) / (lscale.max - lscale.min)) * 2 * A - A;
  const pt = (deg: number, r: number) => {
    const a = ((deg - 90) * Math.PI) / 180;
    return [100 + r * Math.cos(a), 110 + r * Math.sin(a)];
  };
  const arc = (from: number, to: number, r: number) => {
    const [x1, y1] = pt(ang(from), r);
    const [x2, y2] = pt(ang(to), r);
    const large = ang(to) - ang(from) > 180 ? 1 : 0;
    return `M ${x1} ${y1} A ${r} ${r} 0 ${large} 1 ${x2} ${y2}`;
  };
  // A light damping so the needle moves like a coil, not in 40 ms steps.
  const [shown, setShown] = useState<number | null>(null);
  const target = value == null ? null : value - std.target;
  useEffect(() => {
    if (target == null) {
      // eslint-disable-next-line react-hooks/set-state-in-effect
      setShown(null);
      return;
    }
    let raf = 0;
    const tick = () => {
      setShown((s) => {
        if (s == null) return target;
        const n = s + (target - s) * 0.25;
        return Math.abs(n - target) < 0.02 ? target : n;
      });
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    const stop = setTimeout(() => cancelAnimationFrame(raf), 200);
    return () => {
      cancelAnimationFrame(raf);
      clearTimeout(stop);
    };
  }, [target]);
  const iLu = integrated == null ? null : integrated - std.target;
  const [nx, ny] = pt(ang(shown ?? lscale.min), 78);
  const ticks = lscale.marks;
  return (
    <svg className="am-needle" viewBox="-14 -6 228 156" onClick={onToggle}>
      <path d={arc(lscale.min, -std.tol, 84)} className="am-arc blue" />
      <path d={arc(-std.tol, std.tol, 84)} className="am-arc green" />
      <path d={arc(std.tol, lscale.max, 84)} className="am-arc red" />
      {ticks.map((t) => {
        const [x1, y1] = pt(ang(t), 90);
        const [x2, y2] = pt(ang(t), t === 0 ? 100 : 96);
        const [tx, ty] = pt(ang(t), 108);
        return (
          <g key={t}>
            <line x1={x1} y1={y1} x2={x2} y2={y2} className={`am-tick ${t === 0 ? "zero" : ""}`} />
            <text x={tx} y={ty} className="am-tick-text">
              {relative ? (t > 0 ? `+${t}` : `${t}`) : `${t + std.target}`}
            </text>
          </g>
        );
      })}
      {iLu != null ? (
        <polygon
          className="am-imark"
          points={(() => {
            const a = ang(iLu);
            const [x0, y0] = pt(a, 70);
            const [x1, y1] = pt(a - 4, 60);
            const [x2, y2] = pt(a + 4, 60);
            return `${x0},${y0} ${x1},${y1} ${x2},${y2}`;
          })()}
        />
      ) : null}
      {shown != null ? <line x1={100} y1={110} x2={nx} y2={ny} className="am-pointer" /> : null}
      <circle cx={100} cy={110} r={5} className="am-hub" />
      <text x={100} y={140} className="am-needle-label">
        {label} {shown == null ? "" : `${shown >= 0 ? "+" : ""}${shown.toFixed(1)} LU`}
      </text>
    </svg>
  );
}

function SettingsMenu({ cfg, update, onClose }: { cfg: Settings; update: (p: Partial<Settings>) => void; onClose: () => void }) {
  return (
    <div className="am-menu" onClick={onClose}>
      <div className="am-menu-box" onClick={(e) => e.stopPropagation()}>
        <h3>Meter settings</h3>
        <label>
          Peak scale
          <select className="am-sel" value={cfg.scale} onChange={(e) => update({ scale: e.target.value })}>
            {PEAK_SCALES.map((s) => (
              <option key={s.id} value={s.id}>
                {s.label}
              </option>
            ))}
          </select>
        </label>
        <label>
          Peak hold
          <select className="am-sel" value={String(cfg.holdMs)} onChange={(e) => update({ holdMs: Number(e.target.value) })}>
            <option value="0">Off</option>
            <option value="2000">2 s</option>
            <option value="5000">5 s</option>
            <option value="-1">Until reset</option>
          </select>
        </label>
        <label>
          Loudness standard
          <select className="am-sel" value={cfg.std} onChange={(e) => update({ std: e.target.value })}>
            {STANDARDS.map((s) => (
              <option key={s.id} value={s.id}>
                {s.label}
              </option>
            ))}
          </select>
        </label>
        <label>
          Loudness scale
          <select className="am-sel" value={cfg.lscale} onChange={(e) => update({ lscale: e.target.value })}>
            {LOUDNESS_SCALES.map((s) => (
              <option key={s.id} value={s.id}>
                {s.label}
              </option>
            ))}
          </select>
        </label>
        <label className="am-check">
          <input type="checkbox" checked={cfg.relative} onChange={(e) => update({ relative: e.target.checked })} />
          Loudness relative to target (LU)
        </label>
        <label className="am-check">
          <input type="checkbox" checked={cfg.agc} onChange={(e) => update({ agc: e.target.checked })} />
          Goniometer auto gain
        </label>
        <p className="am-hint">Double-tap the bar graphs to reset peak hold and max. Tap the needle to switch S / M.</p>
        <button className="am-btn wide" onClick={onClose}>
          Done
        </button>
      </div>
    </div>
  );
}
