"use client";

import { useCallback, useEffect, useState } from "react";
import {
  fetchSt2110Input,
  fetchSt2110OutputTransport,
  setSt2110OutputTransport,
  type St2110InputDetail,
  type St2110OutputSender,
  type St2110OutputTransport,
} from "@/lib/api";
import { useSt2110 } from "./useSt2110";

/** Side panel for a graph node: an input's or an output's transport (legs, SDP). */
export default function NodeDetails({
  kind,
  device,
  onClose,
}: {
  kind: "input" | "output";
  device: number;
  onClose: () => void;
}) {
  return (
    <aside className="s2-gpanel" onClick={(e) => e.stopPropagation()}>
      <div className="s2-gpanel-head">
        <div className="s2-panel-title">{kind === "input" ? `RX ${device}` : `TX ${device}`}</div>
        <button type="button" className="s2-btn sm" onClick={onClose} aria-label="Close">
          <i className="fa-solid fa-xmark" aria-hidden />
        </button>
      </div>
      <div className="s2-gpanel-body">{kind === "input" ? <InputDetails device={device} /> : <OutputDetails device={device} />}</div>
    </aside>
  );
}

const LEG_NAMES = ["Red", "Blue"];

function InputDetails({ device }: { device: number }) {
  const { tick } = useSt2110();
  const [d, setD] = useState<St2110InputDetail | null>(null);
  const [error, setError] = useState<string | null>(null);
  // Reload every few seconds: a controller may reroute the input.
  const slow = Math.floor(tick / 5);
  useEffect(() => {
    fetchSt2110Input(device)
      .then((v) => {
        setD(v);
        setError(null);
      })
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, [device, slow]);

  if (error) return <div className="s2-err">{error}</div>;
  if (!d) return <div className="s2-muted">Loading…</div>;
  const receivers = [...d.receivers].sort((a, b) => order(a.format) - order(b.format));
  return (
    <>
      <p className="s2-muted s2-gpanel-note">Set by the NMOS controller (IS-05). Shown as received.</p>
      {receivers.map((r) => (
        <section key={r.receiver_id} className="s2-gsec">
          <h4>
            {cap(r.format)} receiver <span className={`s2-chip ${r.master_enable ? "on" : ""}`}>{r.master_enable ? "Enabled" : "Off"}</span>
          </h4>
          <table className="s2-gtable">
            <thead>
              <tr>
                <th>Leg</th>
                <th>Group</th>
                <th>Source</th>
                <th>Port</th>
                <th>Interface</th>
              </tr>
            </thead>
            <tbody>
              {r.legs.map((l, i) => (
                <tr key={i} className={l.rtp_enabled ? "" : "off"}>
                  <td>{LEG_NAMES[i] ?? i + 1}</td>
                  <td>{l.multicast_ip ?? "—"}</td>
                  <td>{l.source_ip ?? "any"}</td>
                  <td>{String(l.destination_port ?? "—")}</td>
                  <td>{String(l.interface_ip ?? "—")}</td>
                </tr>
              ))}
            </tbody>
          </table>
          <Ids pairs={[["Receiver", r.receiver_id], ["Sender", r.sender_id]]} />
          <Sdp sdp={r.sdp} name={`rx${device}-${r.format}.sdp`} />
        </section>
      ))}
    </>
  );
}

function OutputDetails({ device }: { device: number }) {
  const [t, setT] = useState<St2110OutputTransport | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(() => {
    fetchSt2110OutputTransport(device)
      .then((v) => {
        setT(v);
        setError(null);
      })
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, [device]);
  useEffect(load, [load]);

  if (error && !t) return <div className="s2-err">{error}</div>;
  if (!t) return <div className="s2-muted">Loading…</div>;
  const senders = [...t.senders].sort((a, b) => order(a.format) - order(b.format));
  return (
    <>
      <p className="s2-muted s2-gpanel-note">
        Changing a destination activates at once, through IS-05 like a controller would. An NMOS controller can change it again.
      </p>
      {senders.map((s) => (
        <SenderSection key={s.sender_id} device={device} s={s} onSaved={setT} />
      ))}
    </>
  );
}

type LegForm = { ip: string; port: string; on: boolean };

function SenderSection({ device, s, onSaved }: { device: number; s: St2110OutputSender; onSaved: (t: St2110OutputTransport) => void }) {
  const fromActive = useCallback(
    (): LegForm[] =>
      s.legs.map((l) => ({ ip: String(l.destination_ip ?? ""), port: String(l.destination_port ?? ""), on: l.rtp_enabled })),
    [s.legs],
  );
  const [legs, setLegs] = useState<LegForm[]>(fromActive);
  const [enable, setEnable] = useState(s.master_enable);
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Follow the engine's values while not editing.
  const active = fromActive();
  const dirty = enable !== s.master_enable || legs.some((l, i) => l.ip !== active[i]?.ip || l.port !== active[i]?.port || l.on !== active[i]?.on);
  useEffect(() => {
    if (!dirty) {
      setLegs(fromActive());
      setEnable(s.master_enable);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [s]);

  const format = s.format === "audio" ? "audio" : "video";
  const bad = legs.some((l) => l.on && (!isMulticast(l.ip) || !validPort(l.port)));

  const apply = async () => {
    setBusy(true);
    setError(null);
    try {
      const t = await setSt2110OutputTransport(device, {
        format,
        master_enable: enable,
        legs: legs.map((l) => ({ destination_ip: l.ip.trim(), destination_port: Number(l.port), rtp_enabled: l.on })),
      });
      setConfirm(false);
      onSaved(t);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const set = (i: number, patch: Partial<LegForm>) => setLegs((ls) => ls.map((l, j) => (j === i ? { ...l, ...patch } : l)));

  return (
    <section className="s2-gsec">
      <h4>
        {cap(s.format)} sender
        <label className="s2-gtoggle">
          <input type="checkbox" checked={enable} onChange={(e) => setEnable(e.target.checked)} /> Enabled
        </label>
      </h4>
      <table className="s2-gtable">
        <thead>
          <tr>
            <th>Leg</th>
            <th>On</th>
            <th>Multicast group</th>
            <th>Port</th>
            <th>Source</th>
          </tr>
        </thead>
        <tbody>
          {legs.map((l, i) => (
            <tr key={i} className={l.on ? "" : "off"}>
              <td>{LEG_NAMES[i] ?? i + 1}</td>
              <td>
                <input type="checkbox" checked={l.on} onChange={(e) => set(i, { on: e.target.checked })} />
              </td>
              <td>
                <input
                  className={`s2-ginput${l.on && !isMulticast(l.ip) ? " bad" : ""}`}
                  value={l.ip}
                  placeholder="239.x.x.x"
                  onChange={(e) => set(i, { ip: e.target.value })}
                />
              </td>
              <td>
                <input
                  className={`s2-ginput port${l.on && !validPort(l.port) ? " bad" : ""}`}
                  value={l.port}
                  inputMode="numeric"
                  onChange={(e) => set(i, { port: e.target.value })}
                />
              </td>
              <td className="s2-muted">{String(s.legs[i]?.source_ip ?? "—")}</td>
            </tr>
          ))}
        </tbody>
      </table>
      {dirty ? (
        <div className="s2-gactions">
          {confirm ? (
            <>
              <span className="s2-muted">The output moves on air now.</span>
              <button type="button" className="s2-btn sm primary" disabled={busy || bad} onClick={apply}>
                Apply
              </button>
              <button type="button" className="s2-btn sm" disabled={busy} onClick={() => setConfirm(false)}>
                Back
              </button>
            </>
          ) : (
            <>
              <button type="button" className="s2-btn sm primary" disabled={bad} onClick={() => setConfirm(true)}>
                Apply…
              </button>
              <button
                type="button"
                className="s2-btn sm"
                onClick={() => {
                  setLegs(fromActive());
                  setEnable(s.master_enable);
                }}
              >
                Revert
              </button>
            </>
          )}
        </div>
      ) : null}
      {error ? <div className="s2-err">{error}</div> : null}
      <Ids pairs={[["Sender", s.sender_id], ["Receiver", s.receiver_id]]} />
      <Sdp sdp={s.sdp} name={`tx${device}-${s.format}.sdp`} />
    </section>
  );
}

function Ids({ pairs }: { pairs: [string, string | null][] }) {
  return (
    <div className="s2-gids">
      {pairs.map(([k, v]) => (
        <div key={k}>
          <span className="s2-muted">{k} id</span> <code>{v ?? "—"}</code>
        </div>
      ))}
    </div>
  );
}

function Sdp({ sdp, name }: { sdp: string | null; name: string }) {
  const [copied, setCopied] = useState(false);
  if (!sdp) return <div className="s2-muted">No SDP.</div>;
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(sdp);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch {
      setCopied(false);
    }
  };
  const download = () => {
    const url = URL.createObjectURL(new Blob([sdp], { type: "application/sdp" }));
    const a = document.createElement("a");
    a.href = url;
    a.download = name;
    a.click();
    URL.revokeObjectURL(url);
  };
  return (
    <div className="s2-gsdp">
      <div className="s2-gsdp-head">
        <span>SDP</span>
        <button type="button" className="s2-btn sm" onClick={copy}>
          <i className="fa-solid fa-copy" aria-hidden /> {copied ? "Copied" : "Copy"}
        </button>
        <button type="button" className="s2-btn sm" onClick={download}>
          <i className="fa-solid fa-download" aria-hidden /> Download
        </button>
      </div>
      <pre>{sdp.replace(/\r\n/g, "\n")}</pre>
    </div>
  );
}

function order(f: string): number {
  return f === "video" ? 0 : f === "audio" ? 1 : 2;
}

function cap(s: string): string {
  return s.charAt(0).toUpperCase() + s.slice(1);
}

function isMulticast(ip: string): boolean {
  const m = ip.trim().match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
  if (!m) return false;
  const o = m.slice(1).map(Number);
  return o.every((x) => x <= 255) && o[0] >= 224 && o[0] <= 239;
}

function validPort(p: string): boolean {
  const n = Number(p);
  return Number.isInteger(n) && n > 0 && n < 65536;
}
