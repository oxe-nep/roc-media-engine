"use client";

import { useEffect, useMemo, useState } from "react";
import { useDashboard, useMeterLevels } from "@/hooks/useDashboard";
import { fmtDuration, inputStream, signalOf, snapshotURL, useSt2110 } from "./useSt2110";
import InputPanel from "./InputPanel";
import ScheduleDialog, { fmtTime } from "./ScheduleDialog";
import {
  addSt2110Channel,
  fetchMezzRecorders,
  gangStart,
  gangStop,
  startHqRecording,
  stopHqRecording,
  type GangResult,
  type MezzRecorderStatus,
  type RecordingInfo,
  type St2110ChannelInput,
} from "@/lib/api";
import { idRanges } from "@/components/EncodePresetsEditor";

type Size = "s" | "m" | "l";
const SIZE_PX: Record<Size, number> = { s: 220, m: 300, l: 420 };

const isRec = (r?: RecordingInfo) => r?.hq?.status === "recording" || r?.proxy?.status === "recording";
const hqOn = (r?: RecordingInfo) => r?.hq?.status === "recording";

/** Channels started together (same first frame); kept across reloads. */
type Gang = { ids: number[]; proxy: boolean; armedAt: number };
const GANG_KEY = "s2-gang";

function loadGang(): Gang | null {
  try {
    const g = JSON.parse(window.localStorage.getItem(GANG_KEY) ?? "null");
    return g && Array.isArray(g.ids) ? (g as Gang) : null;
  } catch {
    return null;
  }
}

function saveGang(g: Gang | null) {
  if (g) window.localStorage.setItem(GANG_KEY, JSON.stringify(g));
  else window.localStorage.removeItem(GANG_KEY);
}

const baseName = (p?: string | null) => (p ?? "").split("/").pop() ?? "";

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
  const [gang, setGang] = useState<Gang | null>(null);
  const [withProxy, setWithProxy] = useState(false);
  const [phase, setPhase] = useState<"arming" | "stopping" | null>(null);
  const [mezz, setMezz] = useState<MezzRecorderStatus[]>([]);
  const channels = useMemo(() => outputs?.channels ?? [], [outputs]);

  useEffect(() => {
    setGang(loadGang());
    setWithProxy(window.localStorage.getItem("s2-gang-proxy") === "1");
  }, []);

  // The group ends when none of its channels records any more (a few seconds of grace after arming).
  const gangLive = gang ? gang.ids.filter((id) => hqOn(recordings[id])) : [];
  useEffect(() => {
    if (gang && gangLive.length === 0 && Date.now() - gang.armedAt > 5000 && phase == null) {
      setGang(null);
      saveGang(null);
    }
  }, [gang, gangLive.length, phase]);

  // Recorder health (start timecode, repeated frames, audio gaps) while a group runs.
  useEffect(() => {
    if (!gang) return;
    let alive = true;
    const tick = () => fetchMezzRecorders().then((m) => alive && setMezz(m)).catch(() => {});
    tick();
    const t = window.setInterval(tick, 2000);
    return () => {
      alive = false;
      window.clearInterval(t);
    };
  }, [gang]);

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

  const recSel = sel.filter((id) => !hqOn(recordings[id]));
  const stopSel = sel.filter((id) => hqOn(recordings[id]));

  const failures = (results: GangResult[]) =>
    results.filter((r) => !r.ok).map((r) => `${names[r.id] ?? r.id}: ${r.error ?? "failed"}`);

  /** Start the selected channels on one common frame. */
  const recGang = async (ids: number[]) => {
    if (ids.length === 1) return bulk(ids, startHqRecording);
    setBusy(true);
    setPhase("arming");
    setError(null);
    try {
      const r = await gangStart(ids, withProxy);
      const started = r.results.filter((x) => x.ok).map((x) => x.id);
      const g = started.length ? { ids: started, proxy: withProxy, armedAt: Date.now() } : null;
      setGang(g);
      saveGang(g);
      const f = failures(r.results);
      if (f.length) setError(f.join(" · "));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
      setPhase(null);
    }
  };

  /** Stop channels on one common frame (waits until every file is closed). */
  const stopGang = async (ids: number[], proxy: boolean) => {
    if (!ids.length) return;
    if (!window.confirm(`Stop recording on ${ids.length} channel(s) together?`)) return;
    setBusy(true);
    setPhase("stopping");
    setError(null);
    try {
      const r = await gangStop(ids, proxy);
      const f = failures(r.results);
      if (f.length) setError(f.join(" · "));
      if (gang && gang.ids.every((id) => ids.includes(id) || !hqOn(recordings[id]))) {
        setGang(null);
        saveGang(null);
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
      setPhase(null);
    }
  };

  const mezzOf = (id: number) => {
    const f = baseName(recordings[id]?.hq?.file_path);
    return f ? mezz.find((m) => baseName(m.path) === f) : undefined;
  };
  const gangMezz = gang ? gang.ids.map(mezzOf).filter((m): m is MezzRecorderStatus => !!m) : [];
  const tcs = [...new Set(gangMezz.map((m) => m.start_tc).filter(Boolean))];
  const repeated = gangMezz.reduce((a, m) => a + m.repeated, 0);
  const audioGaps = gangMezz.reduce((a, m) => a + m.audio_filled, 0);
  const elapsed = gang ? Math.max(0, ...gang.ids.map((id) => recordings[id]?.hq?.elapsed_sec ?? 0)) : 0;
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
            <button
              type="button"
              className="s2-btn rec"
              disabled={busy || !recSel.length}
              title={recSel.length > 1 ? "Start all on the same frame (same start timecode)" : "Start recording"}
              onClick={() => recGang(recSel)}
            >
              <i className="fa-solid fa-circle" aria-hidden /> {phase === "arming" ? "Arming…" : recSel.length > 1 ? `ISO REC ${recSel.length}` : `REC ${recSel.length}`}
            </button>
            <label className="s2-check s2-small" title="Also start the H.264 proxy file on each channel (not frame-exact)">
              <input
                type="checkbox"
                checked={withProxy}
                onChange={(e) => {
                  setWithProxy(e.target.checked);
                  window.localStorage.setItem("s2-gang-proxy", e.target.checked ? "1" : "0");
                }}
              />{" "}
              + proxy
            </label>
            <button type="button" className="s2-btn" disabled={busy || !stopSel.length} onClick={() => stopGang(stopSel, withProxy)}>
              <i className="fa-solid fa-stop" aria-hidden /> {phase === "stopping" ? "Stopping…" : `Stop ${stopSel.length}`}
            </button>
            <button type="button" className="s2-btn" disabled={busy} onClick={() => setSchedule(sel)}>
              <i className="fa-regular fa-clock" aria-hidden /> Schedule…
            </button>
            <button type="button" className="s2-link s2-small" onClick={() => setSelected(new Set())}>
              Clear selection
            </button>
          </>
        ) : (
          <span className="s2-muted s2-small">
            Tick tiles to record several channels as ISOs — they start and stop on the same frame — or to schedule them.
          </span>
        )}
        {error ? <span className="s2-err">{error}</span> : null}
      </div>

      {gang ? (
        <div className="s2-gang">
          <span className="s2-gang-tag">
            <i className="fa-solid fa-link" aria-hidden /> ISO group
          </span>
          <span>
            RX {idRanges(gang.ids)}
            {gang.proxy ? " + proxy" : ""}
          </span>
          <span className="s2-mono">{fmtDuration(elapsed)}</span>
          {tcs.length ? (
            <span title="Start timecode of the first frame">
              Start TC <b className="s2-mono">{tcs.join(" / ")}</b>
              {tcs.length > 1 ? <span className="s2-err"> — not aligned</span> : null}
            </span>
          ) : null}
          <span className={gangLive.length < gang.ids.length ? "s2-warn" : "s2-muted"}>
            {gangLive.length}/{gang.ids.length} recording
          </span>
          {gangMezz.length ? (
            <span className={repeated || audioGaps ? "s2-warn" : "s2-ok"}>
              {repeated || audioGaps
                ? `${repeated} repeated frames · ${Math.round(audioGaps / 48)} ms audio filled`
                : "no dropped frames"}
            </span>
          ) : null}
          <span className="s2-gang-actions">
            <button type="button" className="s2-link s2-small" onClick={() => setSelected(new Set(gang.ids))}>
              Select group
            </button>
            <button type="button" className="s2-btn" disabled={busy || !gangLive.length} onClick={() => stopGang(gangLive, gang.proxy)}>
              <i className="fa-solid fa-stop" aria-hidden /> {phase === "stopping" ? "Stopping…" : "Stop group"}
            </button>
          </span>
        </div>
      ) : null}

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
            ganged={!!gang?.ids.includes(c.id)}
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
  ganged: boolean;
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
            ● {hq ? "REC" : "PROXY"} {fmtDuration(elapsed)}
            {hq && props.ganged ? <i className="fa-solid fa-link s2-rec-link" title="ISO group" aria-hidden /> : null}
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
