"use client";

import { useEffect, useRef, useState } from "react";
import { fetchSt2110, type St2110Status, type St2110Stream } from "@/lib/api";

/** ST 2110 receive statistics: is everything the sender sends arriving? */

const POLL_MS = 1000;
const LEG_NAMES = ["Red", "Blue"];

type Sev = "good" | "warning" | "critical";
const SEV_ICON: Record<Sev, string> = { good: "●", warning: "▲", critical: "■" };

const nf = new Intl.NumberFormat("en-US");
const n = (v?: number | null) => (v == null ? "—" : nf.format(v));

function fmtAgo(s: number): string {
  if (s < 60) return `${s.toFixed(s < 10 ? 1 : 0)} s ago`;
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  return `${Math.floor(s / 3600)} h ago`;
}

function Sev({ sev, children, title }: { sev: Sev; children: React.ReactNode; title?: string }) {
  return (
    <span className={`sysm-sev ${sev}`} title={title}>
      <span aria-hidden>{SEV_ICON[sev]}</span> {children}
    </span>
  );
}

function stateOf(s: St2110Stream): { sev: Sev; label: string; title?: string } {
  const st = s.status;
  if (!st.running) return { sev: "critical", label: st.error ? "Error" : "Stopped", title: st.error ?? undefined };
  const x = st.stats;
  if (!x) return { sev: "warning", label: "Starting" };
  if (x.ok) {
    return {
      sev: "good",
      label: "Complete",
      title: x.last_problem_s_ago != null ? `Last loss ${fmtAgo(x.last_problem_s_ago)}` : "No loss since start",
    };
  }
  if (st.units_per_sec < 1) return { sev: "critical", label: "No data" };
  if (x.last_problem_s_ago != null) return { sev: "warning", label: `Loss ${fmtAgo(x.last_problem_s_ago)}` };
  return { sev: "warning", label: "Rate off" };
}

/** Per-leg bit rate from the change in byte counters between polls. */
type Prev = { at: number; bytes: Map<string, number> };

export default function St2110Panel({ open }: { open: boolean }) {
  const [data, setData] = useState<St2110Status | null | undefined>(undefined);
  const [mbps, setMbps] = useState<Map<string, number>>(new Map());
  const prev = useRef<Prev | null>(null);

  useEffect(() => {
    if (!open) return;
    let alive = true;
    const poll = async () => {
      try {
        const d = await fetchSt2110();
        if (!alive) return;
        setData(d);
        if (d) {
          const now = performance.now();
          const bytes = new Map<string, number>();
          d.streams.forEach((s) =>
            s.status.stats?.legs.forEach((l, i) => bytes.set(`${s.device}-${s.kind}-${i}`, l.bytes)),
          );
          const p = prev.current;
          if (p) {
            const dt = (now - p.at) / 1000;
            const rates = new Map<string, number>();
            bytes.forEach((b, k) => {
              const before = p.bytes.get(k);
              if (before != null && dt > 0 && b >= before) rates.set(k, ((b - before) * 8) / dt / 1e6);
            });
            setMbps(rates);
          }
          prev.current = { at: now, bytes };
        }
      } catch {
        // Keep the last data; the system pill already reports a dead engine.
      }
    };
    poll();
    const t = setInterval(poll, POLL_MS);
    return () => {
      alive = false;
      clearInterval(t);
      prev.current = null;
    };
  }, [open]);

  if (!data) return null;
  const streams = [...data.streams].sort((a, b) => a.device - b.device || a.kind.localeCompare(b.kind));

  return (
    <>
      <h3 className="sysm-section">ST 2110 receive</h3>
      {data.init_error || data.rx?.error ? (
        <div className="sysm-sev critical">
          <span aria-hidden>■</span> {data.init_error ?? data.rx?.error}
        </div>
      ) : null}
      {streams.length === 0 && data.failed.length === 0 ? (
        <div className="sysm-muted">No receiver is routed.</div>
      ) : (
        <div className="sysm-table-wrap">
          <table className="sysm-table">
            <thead>
              <tr>
                <th scope="col">Rx</th>
                <th scope="col">Essence</th>
                <th scope="col">State</th>
                <th scope="col" className="num">Rate</th>
                <th scope="col" className="num" title="Delivered to the channel since the receiver started">
                  Received
                </th>
                <th scope="col" title="Missing after merging both legs: what the channel did not get">
                  Not received
                </th>
                {LEG_NAMES.map((l) => (
                  <th scope="col" key={l} title={`${l} leg: bit rate, packets lost on this leg (of which recovered from the other leg)`}>
                    {l} leg
                  </th>
                ))}
                <th scope="col" className="num" title="Capture (PTP) to assembled, avg (min–max)">
                  Latency
                </th>
              </tr>
            </thead>
            <tbody>
              {streams.map((s) => (
                <StreamRow key={`${s.device}-${s.kind}`} s={s} mbps={mbps} />
              ))}
              {data.failed.map((f) => (
                <tr key={`f-${f.device}-${f.kind}`}>
                  <td className="num">{f.device}</td>
                  <td>{f.kind}</td>
                  <td colSpan={8}>
                    <Sev sev="critical">{f.error}</Sev>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {data.rx?.ports.length ? (
        <div className="sysm-card-sub st2110-nic">
          {data.rx.ports.map((p, i) => {
            const drops = p.imissed + p.ierrors + p.rx_nombuf;
            return (
              <span key={p.pci} title="NIC counters since the engine started; drops here are lost before the receiver sees them">
                NIC {LEG_NAMES[i] ?? p.pci} ({p.pci}): {n(p.ipackets)} packets
                {drops ? (
                  <>
                    {" · "}
                    <Sev sev="warning">
                      missed {n(p.imissed)}, errors {n(p.ierrors)}, no buffer {n(p.rx_nombuf)}
                    </Sev>
                  </>
                ) : (
                  " · no drops"
                )}
              </span>
            );
          })}
          {data.rx.workers?.map((w) => (
            <span key={w.cpu} title="Receive core: share of time spent on packets (the rest is empty polling)">
              Rx CPU {w.cpu}: {w.streams} stream{w.streams === 1 ? "" : "s"} ·{" "}
              {w.busy_pct >= 85 ? (
                <Sev sev="warning">{w.busy_pct.toFixed(0)}% busy</Sev>
              ) : (
                `${w.busy_pct.toFixed(0)}% busy`
              )}
            </span>
          ))}
        </div>
      ) : null}
    </>
  );
}

function StreamRow({ s, mbps }: { s: St2110Stream; mbps: Map<string, number> }) {
  const x = s.status.stats;
  const state = stateOf(s);
  const video = s.kind === "video";
  const rate = s.status.units_per_sec;

  let rateText: string;
  let received: string;
  let notReceived: React.ReactNode = <span className="sysm-muted">—</span>;
  if (video) {
    rateText = `${rate.toFixed(2)}${x?.frame_rate_nominal ? ` / ${x.frame_rate_nominal}` : ""} fps`;
    received = `${n(x?.frames)} frames`;
    if (x) {
      const bad = (x.frames_incomplete ?? 0) + (x.frames_missing ?? 0) + (x.packets_unrecovered ?? 0);
      const text = `${n(x.frames_incomplete)} incomplete · ${n(x.frames_missing)} missing · ${n(x.packets_unrecovered)} of ${n(
        x.packets_expected,
      )} packets`;
      notReceived = bad ? <Sev sev="warning">{text}</Sev> : <span className="sysm-muted">{text}</span>;
    }
  } else {
    rateText = `${rate.toFixed(0)} /s`;
    received = x?.chunks != null ? `${n(Math.floor(x.chunks / 200))} s` : "—";
    if (x) {
      const bad = (x.frames_lost ?? 0) + x.packets_late;
      const text = `${n(x.frames_lost)} samples lost · ${n(x.packets_late)} late`;
      notReceived = bad ? <Sev sev="warning">{text}</Sev> : <span className="sysm-muted">{text}</span>;
    }
  }

  return (
    <tr>
      <td className="num">{s.device}</td>
      <td className="sysm-name" title={`${s.channel_device} · ${s.receiver_id}`}>
        {video ? "Video" : "Audio"} <span className="sysm-muted">{s.format}</span>
      </td>
      <td>
        <Sev sev={state.sev} title={state.title}>
          {state.label}
        </Sev>
      </td>
      <td className="num">{rateText}</td>
      <td className="num">{received}</td>
      <td>{notReceived}</td>
      {LEG_NAMES.map((_, i) => {
        const spec = s.legs[i];
        const leg = x?.legs[i];
        if (!spec) {
          return (
            <td key={i}>
              <span className="sysm-muted">not routed</span>
            </td>
          );
        }
        const r = mbps.get(`${s.device}-${s.kind}-${i}`);
        const silent = r != null && r < 0.01;
        return (
          <td key={i} title={`${spec.source ?? "*"} → ${spec.group}:${spec.port}`}>
            {silent ? (
              <Sev sev="critical">no packets</Sev>
            ) : (
              <span>{r != null ? `${r >= 100 ? r.toFixed(0) : r.toFixed(1)} Mb/s` : "…"}</span>
            )}
            {leg && leg.lost > 0 ? (
              <span className="sysm-muted">
                {" · "}
                {n(leg.lost)} lost{leg.recovered != null ? ` (${n(leg.recovered)} rec.)` : ""}
              </span>
            ) : null}
          </td>
        );
      })}
      <td className="num">
        {x?.latency_ms ? (
          <span title={`min ${x.latency_ms.min} ms · max ${x.latency_ms.max} ms`}>
            {x.latency_ms.avg.toFixed(1)} ms{" "}
            <span className="sysm-muted">
              ({x.latency_ms.min.toFixed(0)}–{x.latency_ms.max.toFixed(0)})
            </span>
          </span>
        ) : (
          <span className="sysm-muted">—</span>
        )}
      </td>
    </tr>
  );
}
