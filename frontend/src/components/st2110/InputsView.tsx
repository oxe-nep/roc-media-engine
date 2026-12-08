"use client";

import { useState } from "react";
import { useDashboard, useMeterLevels } from "@/hooks/useDashboard";
import { inputStream, signalOf, snapshotURL, useSt2110 } from "./useSt2110";
import InputPanel from "./InputPanel";
import { addSt2110Channel, type St2110ChannelInput } from "@/lib/api";

/** All channels as live tiles (1 fps snapshots); click one for preview and controls. */
export default function InputsView() {
  const { outputs, status } = useSt2110();
  const { recordings } = useDashboard();
  const [open, setOpen] = useState<number | null>(null);
  const channels = outputs?.channels ?? [];

  const withSignal = channels.filter((c) => signalOf(inputStream(status, c.input)).state === "ok").length;
  const recording = channels.filter((c) => {
    const r = recordings[c.id];
    return r?.hq?.status === "recording" || r?.proxy?.status === "recording" || r?.status === "recording";
  }).length;

  const openChannel = channels.find((c) => c.id === open);

  return (
    <section>
      <div className="s2-toolbar">
        <span>
          {channels.length} channels · {withSignal} with signal · {recording} recording
        </span>
        <AddChannel onAdded={(id) => setOpen(id)} />
      </div>
      {channels.length === 0 ? <div className="s2-empty">No channels.</div> : null}
      <div className="s2-tiles">
        {channels.map((c) => (
          <InputTile key={c.id} ch={c} selected={open === c.id} onOpen={() => setOpen(c.id)} />
        ))}
      </div>
      {openChannel ? <InputPanel ch={openChannel} onClose={() => setOpen(null)} /> : null}
    </section>
  );
}

function InputTile({ ch, selected, onOpen }: { ch: St2110ChannelInput; selected: boolean; onOpen: () => void }) {
  const { status, tick } = useSt2110();
  const { recordings, streams } = useDashboard();
  const stream = inputStream(status, ch.input);
  const sig = signalOf(stream);
  const rec = recordings[ch.id];
  const hq = rec?.hq?.status === "recording";
  const proxy = rec?.proxy?.status === "recording";
  const [broken, setBroken] = useState(false);
  const fmt = stream?.format ?? streams.find((s) => s.id === ch.id)?.format ?? "";
  const showPicture = stream?.snapshot && sig.state !== "unrouted" && sig.state !== "none" && !broken;

  return (
    <button type="button" className={`s2-tile${selected ? " selected" : ""}${hq || proxy ? " rec" : ""}`} onClick={onOpen}>
      <div className="s2-tile-pic">
        {showPicture ? (
          // eslint-disable-next-line @next/next/no-img-element
          <img src={snapshotURL(stream!.snapshot!, tick)} alt="" onError={() => setBroken(true)} onLoad={() => setBroken(false)} />
        ) : (
          <div className="s2-nosig">{sig.label}</div>
        )}
        {hq || proxy ? <span className="s2-rec">REC{hq && proxy ? "" : hq ? " HQ" : " PROXY"}</span> : null}
        <TileMeters id={ch.id} />
      </div>
      <div className="s2-tile-foot">
        <span className="s2-tile-num">{ch.id}</span>
        <span className="s2-tile-name" title={ch.name}>
          {rec?.name || ch.name}
        </span>
        <span className={`s2-dot ${sig.state}`} title={sig.label} />
        <span className="s2-tile-fmt">{shortFormat(fmt)}</span>
      </div>
    </button>
  );
}

function TileMeters({ id }: { id: number }) {
  const lv = useMeterLevels(id, "encode");
  const chans = lv?.channels?.length ? lv.channels.slice(0, 8) : lv ? [lv.l, lv.r] : [];
  if (!chans.length) return null;
  return (
    <div className="s2-meters" aria-hidden>
      {chans.map((v, i) => (
        <span key={i} style={{ height: `${dbToPct(v)}%` }} className={v > -6 ? "hot" : v > -18 ? "warm" : ""} />
      ))}
    </div>
  );
}

/** dBFS (−60…0) → bar height. */
export function dbToPct(db: number): number {
  if (!Number.isFinite(db)) return 0;
  return Math.max(0, Math.min(100, ((db + 60) / 60) * 100));
}

function shortFormat(f: string): string {
  // `1920x1080i50 10-bit 4:2:2` style strings: keep the mode only.
  const m = f.match(/(\d{3,4})x(\d{3,4})\s*([ip])\s*([\d.]+)/i);
  if (m) return `${m[2]}${m[3].toLowerCase()}${m[4]}`;
  return f.split(" ")[0] ?? "";
}

/** Add a channel on a free (or any) ST 2110 input. */
function AddChannel({ onAdded }: { onAdded: (id: number) => void }) {
  const { outputs, refresh } = useSt2110();
  const [open, setOpen] = useState(false);
  const [name, setName] = useState("");
  const [input, setInput] = useState<number | "">("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const inputs = outputs?.inputs ?? [];
  const used = new Map((outputs?.channels ?? []).filter((c) => c.input != null).map((c) => [c.input as number, c.name]));
  const firstFree = inputs.find((n) => !used.has(n));

  const start = () => {
    setName("");
    setInput(firstFree ?? inputs[0] ?? "");
    setError(null);
    setOpen(true);
  };
  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!name.trim() || input === "") return;
    setBusy(true);
    setError(null);
    try {
      const { id } = await addSt2110Channel(name.trim(), input);
      setOpen(false);
      refresh();
      onAdded(id);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  if (!open) {
    return (
      <button type="button" className="s2-btn" onClick={start} disabled={!inputs.length}>
        <i className="fa-solid fa-plus" aria-hidden /> Add channel
      </button>
    );
  }
  return (
    <form className="s2-addform" onSubmit={submit}>
      <input autoFocus placeholder="Channel name" value={name} onChange={(e) => setName(e.target.value)} />
      <select value={input} onChange={(e) => setInput(Number(e.target.value))}>
        {inputs.map((n) => (
          <option key={n} value={n}>
            Input {n}
            {used.has(n) ? ` (also ${used.get(n)})` : ""}
          </option>
        ))}
      </select>
      <button type="submit" className="s2-btn primary" disabled={busy || !name.trim()}>
        Add
      </button>
      <button type="button" className="s2-btn" onClick={() => setOpen(false)}>
        Cancel
      </button>
      {error ? <span className="s2-err">{error}</span> : null}
    </form>
  );
}
