"use client";

import { useEffect, useRef, useState } from "react";
import { type St2110Stream, type St2110StatusWithSenders } from "@/lib/api";
import { useSt2110 } from "./useSt2110";

/**
 * ST 2110 health: one row per input (video + audio), the outputs, NIC and
 * receive cores. Leg rates come from byte counters over a ~5 s window: the
 * engine publishes counters in batches, so a 1 s difference is often zero.
 */

const LEGS = ["Red", "Blue"];
const WINDOW_MS = 5000;
const nf = new Intl.NumberFormat("sv-SE");
const n = (v?: number | null) => (v == null ? "—" : nf.format(v));

type Sample = { at: number; bytes: Map<string, number> };

function legKey(s: St2110Stream, i: number) {
  return `${s.device}-${s.kind}-${i}`;
}

/** Byte counters the page turns into rates: legs, DPDK ports, host interfaces. */
function counters(status: St2110StatusWithSenders): Map<string, number> {
  const bytes = new Map<string, number>();
  status.streams.forEach((s) => s.status.stats?.legs.forEach((l, i) => bytes.set(legKey(s, i), l.bytes)));
  status.rx?.ports.forEach((p) => {
    if (p.ibytes != null) bytes.set(`port-rx-${p.pci}`, p.ibytes);
    if (p.obytes != null) bytes.set(`port-tx-${p.pci}`, p.obytes);
  });
  status.host_interfaces?.forEach((h) => {
    bytes.set(`if-rx-${h.name}`, h.rx_bytes);
    bytes.set(`if-tx-${h.name}`, h.tx_bytes);
  });
  return bytes;
}

/** Mb/s per counter from the oldest sample in the window to the newest. */
function useRates(status: St2110StatusWithSenders | null): Map<string, number> {
  const hist = useRef<Sample[]>([]);
  const [rates, setRates] = useState<Map<string, number>>(new Map());
  useEffect(() => {
    if (!status) return;
    const now = performance.now();
    const bytes = counters(status);
    const h = hist.current;
    h.push({ at: now, bytes });
    while (h.length > 2 && now - h[1].at >= WINDOW_MS) h.shift();
    const first = h[0];
    const dt = (now - first.at) / 1000;
    if (h.length < 2 || dt < 1.5) return;
    const r = new Map<string, number>();
    bytes.forEach((b, k) => {
      const before = first.bytes.get(k);
      if (before != null && b >= before) r.set(k, ((b - before) * 8) / dt / 1e6);
    });
    setRates(r);
  }, [status]);
  return rates;
}

function mbps(v: number | undefined): string {
  if (v == null) return "…";
  if (v >= 1000) return `${(v / 1000).toFixed(2)} Gb/s`;
  if (v >= 100) return `${v.toFixed(0)} Mb/s`;
  if (v >= 0.05) return `${v.toFixed(1)} Mb/s`;
  return "0";
}

type Sev = "ok" | "warn" | "bad" | "off";

export default function StatsView() {
  const { status } = useSt2110();
  const rates = useRates(status);
  if (!status) return <div className="s2-empty">Loading…</div>;

  const inputs = new Map<number, { video?: St2110Stream; audio?: St2110Stream }>();
  for (const s of status.streams) {
    const e = inputs.get(s.device) ?? {};
    if (s.kind === "video") e.video = s;
    else e.audio = s;
    inputs.set(s.device, e);
  }
  const rows = [...inputs.entries()].sort((a, b) => a[0] - b[0]);
  const senders = [...(status.senders ?? [])].sort((a, b) => a.device - b.device || a.kind.localeCompare(b.kind));
  const ok = rows.filter(([, e]) => e.video?.status.stats?.ok && (!e.audio || e.audio.status.stats?.ok)).length;

  return (
    <div className="s2-stats">
      {status.init_error || status.rx?.error ? <div className="s2-err">{status.init_error ?? status.rx?.error}</div> : null}

      <div className="s2-cards">
        <div className="s2-stat">
          <div className="s2-stat-label">Inputs</div>
          <div className={`s2-stat-value ${ok === rows.length ? "ok" : "warn"}`}>
            {ok} / {rows.length} complete
          </div>
          {status.failed.length ? <div className="s2-err">{status.failed.length} failed</div> : null}
        </div>
        {status.rx?.ports.map((p, i) => {
          const drops = p.imissed + p.ierrors + p.rx_nombuf;
          return (
            <div className="s2-stat" key={p.pci} title={p.pci}>
              <div className="s2-stat-label">NIC {LEGS[i] ?? i}</div>
              <div className={`s2-stat-value ${drops ? "warn" : "ok"}`}>{drops ? `${n(drops)} dropped` : "No drops"}</div>
              <div className="s2-muted s2-small">
                {p.link_up === false ? <span className="s2-err">link down · </span> : null}
                RX {mbps(rates.get(`port-rx-${p.pci}`))} · TX {mbps(rates.get(`port-tx-${p.pci}`))}
              </div>
            </div>
          );
        })}
        <div className="s2-stat">
          <div className="s2-stat-label">Receive cores</div>
          <div className="s2-cores">
            {status.rx?.workers?.map((w) => (
              <span key={w.cpu} title={`CPU ${w.cpu}: ${w.streams} streams, ${w.busy_pct.toFixed(0)} % busy`}>
                <i style={{ height: `${Math.min(100, w.busy_pct)}%` }} className={w.busy_pct >= 85 ? "hot" : ""} />
              </span>
            ))}
          </div>
          <div className="s2-muted s2-small">
            {status.rx?.workers?.length ?? 0} cores · max{" "}
            {Math.max(0, ...(status.rx?.workers ?? []).map((w) => w.busy_pct)).toFixed(0)} % busy
          </div>
        </div>
        {status.rx?.tx?.threads?.length ? (
          <div className="s2-stat">
            <div className="s2-stat-label">Transmit cores</div>
            <div className="s2-cores">
              {status.rx.tx.threads.map((t) => (
                <span key={t.cpu} title={`CPU ${t.cpu}: ${t.streams} streams, ${t.busy_pct.toFixed(0)} % busy`}>
                  <i style={{ height: `${Math.min(100, t.busy_pct)}%` }} className={t.busy_pct >= 85 ? "hot" : ""} />
                </span>
              ))}
            </div>
            <div className="s2-muted s2-small">
              {status.rx.tx.threads.length} cores · {status.rx.tx.streams} streams · max{" "}
              {Math.max(0, ...status.rx.tx.threads.map((t) => t.busy_pct)).toFixed(0)} % busy
            </div>
          </div>
        ) : null}
      </div>

      <h3 className="s2-h2">Inputs</h3>
      <div className="s2-tablewrap">
        <table className="s2-table s2-stats-table">
          <thead>
            <tr>
              <th>Input</th>
              <th>Video</th>
              <th className="num">Frames</th>
              <th>Video loss</th>
              <th>Audio</th>
              <th>Audio loss</th>
              {LEGS.map((l) => (
                <th key={l} title={`${l} leg: video + audio bit rate, hover a cell for packets lost on this leg`}>
                  {l}
                </th>
              ))}
              <th className="num" title="PTP capture time to assembled frame">
                Latency
              </th>
            </tr>
          </thead>
          <tbody>
            {rows.map(([dev, e]) => (
              <InputRow key={dev} dev={dev} video={e.video} audio={e.audio} rates={rates} />
            ))}
            {status.failed.map((f) => (
              <tr key={`f-${f.device}-${f.kind}`}>
                <td className="num">{f.device}</td>
                <td colSpan={8} className="s2-err">
                  {f.kind}: {f.error}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      <Interfaces status={status} rates={rates} />

      <h3 className="s2-h2">Outputs</h3>
      <div className="s2-tablewrap">
        <table className="s2-table">
          <thead>
            <tr>
              <th>TX</th>
              <th>Essence</th>
              <th>Source</th>
              <th>State</th>
              <th className="num">Rate</th>
              <th className="num" title="Frames sent / sent again because the source had no new frame">
                Frames (repeated)
              </th>
              <th className="num" title="Source frames never sent / packets skipped / dropped at the NIC">
                Dropped · skipped · NIC
              </th>
            </tr>
          </thead>
          <tbody>
            {senders.map((s) => (
              <tr key={`${s.device}-${s.kind}`}>
                <td className="num">{s.device}</td>
                <td>{s.kind === "video" ? "Video" : "Audio"}</td>
                <td className="s2-muted" title={s.source}>{sourceName(s.source)}</td>
                <td>
                  <Dot sev={s.status.running ? (s.status.error ? "warn" : "ok") : "bad"} />{" "}
                  {s.status.running ? "Sending" : s.status.error ?? "Stopped"}
                </td>
                <td className="num">{s.status.mbps.toFixed(s.status.mbps >= 100 ? 0 : 1)} Mb/s</td>
                <td className="num">
                  {s.kind === "video" ? (
                    <>
                      {n(s.status.frames)} <span className="s2-muted">({n(s.status.repeated)})</span>
                    </>
                  ) : (
                    "—"
                  )}
                </td>
                <td className="num">
                  {n(s.status.source_dropped)} · {n(s.status.skipped)} · {n(s.status.tx_dropped)}
                </td>
              </tr>
            ))}
            {(status.senders_failed ?? []).map((f) => (
              <tr key={`sf-${f.device}-${f.kind}`}>
                <td className="num">{f.device}</td>
                <td>{f.kind}</td>
                <td colSpan={5} className="s2-err">
                  {f.error}
                </td>
              </tr>
            ))}
            {!senders.length && !(status.senders_failed ?? []).length ? (
              <tr>
                <td colSpan={7} className="s2-muted">
                  No output is enabled by the controller.
                </td>
              </tr>
            ) : null}
          </tbody>
        </table>
      </div>
    </div>
  );
}

function speed(mb?: number | null): string {
  if (!mb) return "";
  return mb >= 1000 ? `${mb / 1000} G` : `${mb} M`;
}

/** DPDK ports (the ST 2110 legs) and the host's kernel interfaces. */
function Interfaces({ status, rates }: { status: St2110StatusWithSenders; rates: Map<string, number> }) {
  const ports = status.rx?.ports ?? [];
  const txPorts = status.rx?.tx?.ports ?? [];
  const host = status.host_interfaces ?? [];
  const netdev = (pci: string) => host.find((h) => h.pci === pci)?.name;
  const [showIdle, setShowIdle] = useState(false);
  // Unused ports: not up, no address, not an ST 2110 leg.
  const idle = host.filter((h) => h.operstate !== "up" && !h.addresses.length && !ports.some((p) => p.pci === h.pci));
  const shownHost = showIdle ? host : host.filter((h) => !idle.includes(h));
  return (
    <>
      <h3 className="s2-h2">Network interfaces</h3>
      <div className="s2-tablewrap">
        <table className="s2-table s2-if-table">
          <thead>
            <tr>
              <th>ST 2110 port</th>
              <th>Link</th>
              <th className="num">RX</th>
              <th className="num">TX</th>
              <th className="num">RX packets</th>
              <th className="num" title="Missed (queue full) · errors · no mbuf">
                RX drops
              </th>
              <th className="num">TX packets</th>
              <th className="num">TX errors</th>
              <th title="mlx5 send scheduler (hardware pacing): error counters, jitter and wander">Pacing</th>
            </tr>
          </thead>
          <tbody>
            {ports.map((p, i) => {
              const drops = p.imissed + p.ierrors + p.rx_nombuf;
              const sch = txPorts.find((t) => t.pci === p.pci)?.scheduler ?? {};
              const schErr = Object.entries(sch)
                .filter(([k]) => k.endsWith("errors") || k === "sync_lost")
                .reduce((a, [, v]) => a + v, 0);
              const dev = netdev(p.pci);
              return (
                <tr key={p.pci}>
                  <td>
                    <b>{LEGS[i] ?? `Port ${i}`}</b>{" "}
                    <span className="s2-muted s2-small">
                      {p.pci}
                      {dev ? ` · ${dev}` : ""}
                      {p.mac ? ` · ${p.mac}` : ""}
                    </span>
                  </td>
                  <td>
                    {p.link_up == null ? (
                      "—"
                    ) : (
                      <>
                        <Dot sev={p.link_up ? "ok" : "bad"} /> {p.link_up ? `Up ${speed(p.speed_mbps)}` : "Down"}
                      </>
                    )}
                  </td>
                  <td className="num">{mbps(rates.get(`port-rx-${p.pci}`))}</td>
                  <td className="num">{mbps(rates.get(`port-tx-${p.pci}`))}</td>
                  <td className="num">{n(p.ipackets)}</td>
                  <td className="num" title={`missed ${n(p.imissed)} · errors ${n(p.ierrors)} · no mbuf ${n(p.rx_nombuf)}`}>
                    {drops ? <span className="s2-warn-txt">{n(drops)}</span> : <span className="s2-muted">0</span>}
                  </td>
                  <td className="num">{n(p.opackets)}</td>
                  <td className="num">
                    {p.oerrors ? <span className="s2-warn-txt">{n(p.oerrors)}</span> : <span className="s2-muted">0</span>}
                  </td>
                  <td className="s2-small">
                    {Object.keys(sch).length ? (
                      <>
                        {schErr ? <span className="s2-warn-txt">{n(schErr)} errors</span> : <span className="s2-muted">no errors</span>}
                        {sch.jitter != null ? ` · jitter ${n(sch.jitter)} ns` : ""}
                        {sch.wander != null ? ` · wander ${n(sch.wander)} ns` : ""}
                      </>
                    ) : status.rx?.tx ? (
                      <span className="s2-muted">{status.rx.tx.hardware_pacing ? "hardware" : "software"}</span>
                    ) : (
                      <span className="s2-muted">—</span>
                    )}
                  </td>
                </tr>
              );
            })}
            {!ports.length ? (
              <tr>
                <td colSpan={9} className="s2-muted">
                  No DPDK ports.
                </td>
              </tr>
            ) : null}
          </tbody>
        </table>
      </div>

      {host.length ? (
        <div className="s2-tablewrap">
          <table className="s2-table s2-if-table">
            <thead>
              <tr>
                <th>Host interface</th>
                <th>State</th>
                <th>Addresses</th>
                <th className="num">RX</th>
                <th className="num">TX</th>
                <th className="num" title="Receive dropped · receive + transmit errors">
                  Drops · errors
                </th>
                <th className="num">MTU</th>
              </tr>
            </thead>
            <tbody>
              {shownHost.map((h) => {
                const legIdx = ports.findIndex((p) => p.pci === h.pci);
                const up = h.operstate === "up";
                const bad = h.rx_dropped + h.rx_errors + h.tx_errors;
                return (
                  <tr key={h.name}>
                    <td>
                      <b>{h.name}</b>{" "}
                      {legIdx >= 0 ? <span className="s2-if-tag">{LEGS[legIdx] ?? "ST 2110"} · kernel side</span> : null}{" "}
                      <span className="s2-muted s2-small">{h.mac}</span>
                    </td>
                    <td>
                      <Dot sev={up ? "ok" : h.operstate === "down" ? "bad" : "off"} /> {up ? "Up" : h.operstate}{" "}
                      {up && h.speed_mbps ? <span className="s2-muted">{speed(h.speed_mbps)}</span> : null}
                    </td>
                    <td className="s2-small">{h.addresses.length ? h.addresses.join(", ") : <span className="s2-muted">—</span>}</td>
                    <td className="num">{mbps(rates.get(`if-rx-${h.name}`))}</td>
                    <td className="num">{mbps(rates.get(`if-tx-${h.name}`))}</td>
                    <td className="num" title={`RX dropped ${n(h.rx_dropped)} · RX errors ${n(h.rx_errors)} · TX errors ${n(h.tx_errors)}`}>
                      {bad ? (
                        <span className="s2-warn-txt">
                          {n(h.rx_dropped)} · {n(h.rx_errors + h.tx_errors)}
                        </span>
                      ) : (
                        <span className="s2-muted">0</span>
                      )}
                    </td>
                    <td className="num s2-muted">{h.mtu}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
          <div className="s2-muted s2-small s2-if-note">
            The ST 2110 ports also show up here as kernel interfaces; their kernel counters only cover what the kernel
            handles (PTP, IGMP), not the media DPDK receives and sends.
            {idle.length ? (
              <>
                {" "}
                <button type="button" className="s2-link s2-small" onClick={() => setShowIdle((v) => !v)}>
                  {showIdle ? "Hide" : "Show"} {idle.length} unused
                </button>
              </>
            ) : null}
          </div>
        </div>
      ) : null}
    </>
  );
}

/** "channel:5" → "RX 5" etc.; the raw value stays in the cell's tooltip. */
function sourceName(src: string): string {
  if (src.startsWith("multiview")) return "Multiviewer";
  if (src === "playback") return "File playback";
  if (src === "test") return "Test signal";
  if (src === "tc" || src.startsWith("tc:")) return "Timecode inserter";
  const m = /^channel:(\d+)$/.exec(src);
  return m ? `RX ${m[1]}` : src;
}

function Dot({ sev }: { sev: Sev }) {
  const cls = sev === "ok" ? "ok" : sev === "warn" ? "warn" : sev === "bad" ? "none" : "";
  return <span className={`s2-dot ${cls}`} />;
}

function streamSev(s?: St2110Stream): Sev {
  if (!s) return "off";
  if (!s.status.running || s.status.units_per_sec < 1) return "bad";
  return s.status.stats?.ok ? "ok" : "warn";
}

function ago(sec?: number | null): string {
  if (sec == null) return "";
  if (sec < 60) return `${sec.toFixed(0)} s ago`;
  if (sec < 3600) return `${Math.floor(sec / 60)} min ago`;
  return `${Math.floor(sec / 3600)} h ago`;
}

function InputRow({ dev, video, audio, rates }: { dev: number; video?: St2110Stream; audio?: St2110Stream; rates: Map<string, number> }) {
  const vx = video?.status.stats;
  const ax = audio?.status.stats;
  const vLoss = vx ? (vx.frames_incomplete ?? 0) + (vx.frames_missing ?? 0) : 0;
  const aLoss = ax ? (ax.frames_lost ?? 0) : 0;
  return (
    <tr>
      <td className="num">{dev}</td>
      <td>
        <Dot sev={streamSev(video)} /> {video ? video.format.replace(" 10-bit 4:2:2", "") : <span className="s2-muted">not routed</span>}
        {video && video.status.units_per_sec >= 1 && vx?.frame_rate_nominal && Math.abs(video.status.units_per_sec - vx.frame_rate_nominal) > 0.5 ? (
          <span className="s2-warn-txt"> {video.status.units_per_sec.toFixed(1)} fps</span>
        ) : null}
      </td>
      <td className="num">{n(vx?.frames)}</td>
      <td title={vx ? `${n(vx.frames_incomplete)} incomplete · ${n(vx.frames_missing)} missing · ${n(vx.packets_unrecovered)} packets not recovered` : ""}>
        {vx ? (
          vLoss || vx.packets_unrecovered ? (
            <span className="s2-warn-txt">
              {n(vLoss)} frames · {n(vx.packets_unrecovered)} pkts
            </span>
          ) : (
            <span className="s2-muted">none</span>
          )
        ) : null}
        {vx?.last_problem_s_ago != null ? <span className="s2-muted s2-small"> · {ago(vx.last_problem_s_ago)}</span> : null}
      </td>
      <td>
        <Dot sev={streamSev(audio)} /> {audio ? audio.format.replace(/,? ?125 µs.*/, "") : <span className="s2-muted">not routed</span>}
      </td>
      <td title={ax ? `${n(ax.frames_lost)} samples lost · ${n(ax.packets_late)} late` : ""}>
        {ax ? (
          aLoss || ax.packets_late ? (
            <span className="s2-warn-txt">
              {n(aLoss)} samples · {n(ax.packets_late)} late
            </span>
          ) : (
            <span className="s2-muted">none</span>
          )
        ) : null}
      </td>
      {LEGS.map((_, i) => {
        const routed = video?.legs[i] || audio?.legs[i];
        if (!routed) {
          return (
            <td key={i} className="s2-muted">
              —
            </td>
          );
        }
        const vr = video ? rates.get(legKey(video, i)) : undefined;
        const ar = audio ? rates.get(legKey(audio, i)) : undefined;
        const total = vr == null && ar == null ? undefined : (vr ?? 0) + (ar ?? 0);
        const lost = (vx?.legs[i]?.lost ?? 0) + (ax?.legs[i]?.lost ?? 0);
        const rec = vx?.legs[i]?.recovered ?? 0;
        const dead = total != null && total < 0.05;
        const spec = video?.legs[i] ?? audio?.legs[i];
        return (
          <td
            key={i}
            title={[
              spec ? `${spec.source ?? "*"} → ${spec.group}:${spec.port}` : "",
              lost ? `${n(lost)} packets lost on this leg, ${n(rec)} of the video ones recovered from the other leg` : "",
            ]
              .filter(Boolean)
              .join("\n")}
          >
            {dead ? <span className="s2-err-txt">no packets</span> : mbps(total)}
          </td>
        );
      })}
      <td className="num">{vx?.latency_ms ? `${vx.latency_ms.avg.toFixed(1)} ms` : "—"}</td>
    </tr>
  );
}
