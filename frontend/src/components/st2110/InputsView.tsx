"use client";

import { useEffect, useMemo, useState } from "react";
import { useDashboard, useMeterLevels } from "@/hooks/useDashboard";
import { fmtDuration, inputStream, signalOf, snapshotURL, useSt2110 } from "./useSt2110";
import InputPanel from "./InputPanel";
import ScheduleDialog, { fmtTime } from "./ScheduleDialog";
import { addSt2110Channel, startHqRecording, stopHqRecording, type RecordingInfo, type St2110ChannelInput } from "@/lib/api";

type Size = "s" | "m" | "l";
const SIZE_PX: Record<Size, number> = { s: 220, m: 300, l: 420 };

const isRec = (r?: RecordingInfo) => r?.hq?.status === "recording" || r?.proxy?.status === "recording";

/** All channels as live tiles: REC on each tile, select several for bulk REC / schedule. */
export default function InputsView() {
  const { outputs, status } = useSt2110();
  const { recordings } = useDashboard();
  const [open, setOpen] = useState<number | null>(null);
  const [selected, setSelected] = useState<Set<number>>(new Set());
  const [schedule, setSchedule] = useState<number[] | null>(null);
  const [size, setSize] = useState<Size>("m");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const channels = useMemo(() => outputs?.channels ?? [], [outputs]);

  useEffect(() => {
    const s = window.localStorage.getItem("s2-tile-size");
    if (s === "s" || s === "m" || s === "l") setSize(s);
  }, []);
  const pickSize = (s: Size) => {
    setSize(s);
    window.localStorage.setItem("s2-tile-size", s);
  };

  // Drop selections of channels that no longer exist.
  useEffect(() => {
    setSelected((cur) => new Set([...cur].filter((id) => channels.some((c) => c.id === id))));
  }, [channels]);

  const names = useMemo(
    () => Object.fromEntries(channels.map((c) => [c.id, recordings[c.id]?.name || c.name])) as Record<number, string>,
    [channels, recordings],
  );
  const withSignal = channels.filter((c) => signalOf(inputStream(status, c.input)).state === "ok").length;
  const recording = channels.filter((c) => isRec(recordings[c.id])).length;
  const scheduled = channels.filter((c) => recordings[c.id]?.schedule).length;
  const sel = channels.filter((c) => selected.has(c.id)).map((c) => c.id);

  const toggle = (id: number) =>
    setSelected((cur) => {
      const n = new Set(cur);
      if (n.has(id)) n.delete(id);
      else n.add(id);
      return n;
    });

  const bulk = async (ids: number[], f: (id: number) => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    const failed: string[] = [];
    await Promise.all(
      ids.map((id) =>
        f(id).catch((e) => failed.push(`${names[id] ?? id}: ${e instanceof Error ? e.message : String(e)}`)),
      ),
    );
    setBusy(false);
    if (failed.length) setError(failed.join(" · "));
  };

  const recSel = sel.filter((id) => recordings[id]?.hq?.status !== "recording");
  const stopSel = sel.filter((id) => recordings[id]?.hq?.status === "recording");
  const openChannel = channels.find((c) => c.id === open);

  return (
    <section>
      <div className="s2-toolbar">
        <span>
          {channels.length} channels · {withSignal} with signal · {recording} recording
          {scheduled ? ` · ${scheduled} scheduled` : ""}
        </span>
        <div className="s2-row s2-nomargin">
          <div className="s2-seg" role="group" aria-label="Tile size">
            {(["s", "m", "l"] as Size[]).map((s) => (
              <button key={s} type="button" className={size === s ? "active" : ""} onClick={() => pickSize(s)}>
                {s.toUpperCase()}
              </button>
            ))}
          </div>
          <AddChannel onAdded={(id) => setOpen(id)} />
        </div>
      </div>

      <div className={`s2-bulk${sel.length ? " on" : ""}`}>
        <label className="s2-check">
          <input
            type="checkbox"
            checked={sel.length > 0 && sel.length === channels.length}
            ref={(el) => {
              if (el) el.indeterminate = sel.length > 0 && sel.length < channels.length;
            }}
            onChange={(e) => setSelected(e.target.checked ? new Set(channels.map((c) => c.id)) : new Set())}
          />{" "}
          {sel.length ? `${sel.length} selected` : "Select"}
        </label>
        {sel.length ? (
          <>
            <button type="button" className="s2-btn rec" disabled={busy || !recSel.length} onClick={() => bulk(recSel, startHqRecording)}>
              <i className="fa-solid fa-circle" aria-hidden /> REC {recSel.length}
            </button>
            <button
              type="button"
              className="s2-btn"
              disabled={busy || !stopSel.length}
              onClick={() => {
                if (window.confirm(`Stop recording on ${stopSel.length} channel(s)?`)) bulk(stopSel, stopHqRecording);
              }}
            >
              <i className="fa-solid fa-stop" aria-hidden /> Stop {stopSel.length}
            </button>
            <button type="button" className="s2-btn" disabled={busy} onClick={() => setSchedule(sel)}>
              <i className="fa-regular fa-clock" aria-hidden /> Schedule…
            </button>
            <button type="button" className="s2-link s2-small" onClick={() => setSelected(new Set())}>
              Clear selection
            </button>
          </>
        ) : (
          <span className="s2-muted s2-small">Tick tiles to record or schedule several channels at once.</span>
        )}
        {error ? <span className="s2-err">{error}</span> : null}
      </div>

      {channels.length === 0 ? <div className="s2-empty">No channels. Add one with “Add channel”.</div> : null}
      <div className={`s2-split${openChannel ? " with-panel" : ""}`}>
      <div className="s2-tiles" style={{ gridTemplateColumns: `repeat(auto-fill, minmax(${SIZE_PX[size]}px, 1fr))` }}>
        {channels.map((c) => (
          <InputTile
            key={c.id}
            ch={c}
            name={names[c.id]}
            open={open === c.id}
            selected={selected.has(c.id)}
            compact={size === "s"}
            onOpen={() => setOpen(c.id)}
            onToggle={() => toggle(c.id)}
            onSchedule={() => setSchedule([c.id])}
          />
        ))}
      </div>
      {openChannel ? <InputPanel ch={openChannel} onClose={() => setOpen(null)} onSchedule={() => setSchedule([openChannel.id])} /> : null}
      </div>
      {schedule ? <ScheduleDialog ids={schedule} names={names} recordings={recordings} onClose={() => setSchedule(null)} /> : null}
    </section>
  );
}

function InputTile(props: {
  ch: St2110ChannelInput;
  name: string;
  open: boolean;
  selected: boolean;
  compact: boolean;
  onOpen: () => void;
  onToggle: () => void;
  onSchedule: () => void;
}) {
  const { ch, name, open, selected, compact } = props;
  const { status, tick } = useSt2110();
  const { recordings, streams } = useDashboard();
  const stream = inputStream(status, ch.input);
  const sig = signalOf(stream);
  const rec = recordings[ch.id];
  const hq = rec?.hq?.status === "recording";
  const proxy = rec?.proxy?.status === "recording";
  const sched = rec?.schedule;
  const [broken, setBroken] = useState(false);
  const [busy, setBusy] = useState(false);
  const fmt = stream?.format ?? streams.find((s) => s.id === ch.id)?.format ?? "";
  const showPicture = stream?.snapshot && sig.state !== "unrouted" && sig.state !== "none" && !broken;
  const elapsed = rec?.hq?.elapsed_sec ?? rec?.proxy?.elapsed_sec;

  const toggleRec = async (e: React.MouseEvent) => {
    e.stopPropagation();
    if (hq && !window.confirm(`Stop recording ${name}?`)) return;
    setBusy(true);
    try {
      await (hq ? stopHqRecording(ch.id) : startHqRecording(ch.id));
    } catch (err) {
      window.alert(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className={`s2-tile${open ? " open" : ""}${selected ? " selected" : ""}${hq || proxy ? " rec" : ""}`}>
      <button type="button" className="s2-tile-pic" onClick={props.onOpen} aria-label={`Open ${name}`}>
        {showPicture ? (
          // eslint-disable-next-line @next/next/no-img-element
          <img src={snapshotURL(stream!.snapshot!, tick)} alt="" onError={() => setBroken(true)} onLoad={() => setBroken(false)} />
        ) : (
          <div className="s2-nosig">{sig.label}</div>
        )}
        {hq || proxy ? (
          <span className="s2-rec">
            ● {hq && proxy ? "REC" : hq ? "REC" : "PROXY"} {fmtDuration(elapsed)}
          </span>
        ) : null}
        {sched && !(hq || proxy) ? (
          <span className="s2-sched" title={`Scheduled ${fmtTime(sched.start_at)}–${fmtTime(sched.stop_at)}`}>
            <i className="fa-regular fa-clock" aria-hidden /> {fmtTime(sched.start_at)}
          </span>
        ) : null}
        <TileMeters id={ch.id} />
      </button>
      <label className="s2-tile-check" title="Select" onClick={(e) => e.stopPropagation()}>
        <input type="checkbox" checked={selected} onChange={props.onToggle} />
      </label>
      <div className="s2-tile-foot">
        <span className="s2-tile-num">{ch.id}</span>
        <span className="s2-tile-name" title={name}>
          {name}
        </span>
        {!compact ? (
          <>
            <span className={`s2-dot ${sig.state}`} title={sig.label} />
            <span className="s2-tile-fmt">{shortFormat(fmt)}</span>
            <button type="button" className="s2-icon-btn sm" onClick={props.onSchedule} title="Schedule recording" aria-label="Schedule recording">
              <i className="fa-regular fa-clock" aria-hidden />
            </button>
          </>
        ) : null}
        <button
          type="button"
          className={`s2-recbtn${hq ? " on" : ""}`}
          disabled={busy}
          onClick={toggleRec}
          title={hq ? "Stop HQ recording" : "Start HQ recording"}
        >
          {hq ? <i className="fa-solid fa-stop" aria-hidden /> : <i className="fa-solid fa-circle" aria-hidden />}
          {compact ? null : hq ? " STOP" : " REC"}
        </button>
      </div>
    </div>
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
