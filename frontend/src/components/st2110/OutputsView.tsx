"use client";

import { useEffect, useState } from "react";
import { useDashboard } from "@/hooks/useDashboard";
import {
  fetchPlayoutMedia,
  sendPlaybackCmd,
  setSt2110OutputDelay,
  setSt2110OutputFormat,
  setSt2110OutputSource,
  updateTcLoop,
  type PlaybackCmd,
  type PlaybackStatus,
  type PlayoutMediaItem,
  type St2110ChannelInput,
  type St2110Output,
  type TcLoopPosition,
} from "@/lib/api";
import { FIXED_FORMATS, fmtDuration, snapshotURL, sourceInput, sourceKind, useSt2110 } from "./useSt2110";

/** One card per ST 2110 sender: what it plays out and in which format. */
export default function OutputsView() {
  const { outputs } = useSt2110();
  const [media, setMedia] = useState<PlayoutMediaItem[]>([]);

  useEffect(() => {
    const load = () => fetchPlayoutMedia().then(setMedia).catch(() => {});
    load();
    window.addEventListener("roc-library-changed", load);
    return () => window.removeEventListener("roc-library-changed", load);
  }, []);

  if (!outputs) return <div className="s2-empty">Loading…</div>;
  if (!outputs.outputs.length) return <div className="s2-empty">This node has no senders configured.</div>;
  return (
    <div className="s2-outputs">
      {outputs.outputs.map((o) => (
        <OutputCard key={o.device} o={o} channels={outputs.channels} media={media} />
      ))}
    </div>
  );
}

function OutputCard({ o, channels, media }: { o: St2110Output; channels: St2110ChannelInput[]; media: PlayoutMediaItem[] }) {
  const { status, tick, refresh } = useSt2110();
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const video = status?.senders?.find((s) => s.device === o.device && s.kind === "video");
  const failed = status?.senders_failed?.find((s) => s.device === o.device);
  const kind = sourceKind(o.source);
  const inputs = channels.filter((c) => c.input != null);

  const run = async (f: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await f();
      refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const state = !o.enabled
    ? { cls: "unrouted", text: "Not enabled in the controller" }
    : failed
      ? { cls: "none", text: failed.error }
      : video?.status.running
        ? { cls: "ok", text: `Sending ${video.status.mbps.toFixed(0)} Mb/s` }
        : { cls: "warn", text: video?.status.error ?? "Starting" };

  // Source picker value: TC is one choice (its input is set below).
  const pickerValue = kind === "tc" ? "tc" : kind === "multiview" ? "multiview" : o.source;
  const onSource = (v: string) => {
    const tcInput = sourceInput(o.source) ?? inputs[0]?.input ?? 1;
    const next = v === "tc" ? `tc:${tcInput}` : v;
    run(() => setSt2110OutputSource(o.device, next === o.configured_source ? null : next));
  };

  const follows = kind === "channel" || kind === "tc" || kind === "module";

  return (
    <article className="s2-card">
      <div className="s2-card-pic">
        {video?.snapshot && video.status.running ? (
          // eslint-disable-next-line @next/next/no-img-element
          <img src={snapshotURL(video.snapshot, tick)} alt="" />
        ) : (
          <div className="s2-nosig">{o.enabled ? "No picture" : "Off"}</div>
        )}
        {video?.timecode ? <span className="s2-tc-badge">{video.timecode}</span> : null}
      </div>
      <div className="s2-card-body">
        <div className="s2-card-head">
          <div>
            <div className="s2-card-title" title={`NMOS: ${o.label}`}>
              TX {o.device}
            </div>
            <div className="s2-muted s2-small">
              {o.video_legs.length ? o.video_legs.map((l) => l ?? "—").join(" / ") : "No destination"}
            </div>
          </div>
          <span className={`s2-chip ${state.cls}`} title={state.text}>
            {state.text}
          </span>
        </div>

        <div className="s2-grid2">
          <label className="s2-field">
            <span>Source</span>
            <select value={pickerValue} disabled={busy} onChange={(e) => onSource(e.target.value)}>
              <option value="multiview">Multiviewer</option>
              <option value="playback">File playback</option>
              <option value="tc">Timecode inserter</option>
              <option value="test">Test signal</option>
              <optgroup label="Input">
                {inputs.map((c) => (
                  <option key={c.id} value={`channel:${c.input}`}>
                    {c.input} · {c.name}
                  </option>
                ))}
              </optgroup>
              {kind === "module" ? <option value={o.source}>Module {o.source.slice("module:".length)} (set in the graph)</option> : null}
              {kind === "other" ? <option value={o.source}>{o.source}</option> : null}
            </select>
          </label>
          <label className="s2-field">
            <span>Format</span>
            {follows ? (
              <select disabled value="follow">
                <option value="follow">Follows {kind === "module" ? "module" : "input"} · {o.video_format}</option>
              </select>
            ) : (
              <select
                value={o.format_override ?? ""}
                disabled={busy}
                onChange={(e) => run(() => setSt2110OutputFormat(o.device, e.target.value || null))}
              >
                <option value="">Default · {o.format_override ? "config" : o.video_format}</option>
                {FIXED_FORMATS.map((f) => (
                  <option key={f} value={f}>
                    {f}
                  </option>
                ))}
              </select>
            )}
          </label>
        </div>

        {o.source !== o.configured_source ? (
          <div className="s2-muted s2-small">
            Startup source is {o.configured_source} ·{" "}
            <button type="button" className="s2-link" disabled={busy} onClick={() => run(() => setSt2110OutputSource(o.device, null))}>
              switch back
            </button>
          </div>
        ) : null}

        {kind === "channel" ? <DelayControls o={o} onChanged={refresh} /> : null}
        {kind === "tc" ? <TcControls inputs={inputs} /> : null}
        {kind === "playback" ? (
          <PlaybackControls
            pb={o.playback}
            media={media}
            send={(body) => sendPlaybackCmd(o.device, body)}
            idle="The player starts when the controller enables this sender."
          />
        ) : null}
        {error ? <div className="s2-err">{error}</div> : null}
      </div>
    </article>
  );
}

const DELAY_PRESETS = [0, 1, 2, 5, 10];

/** Frames per second of a mode like `1080p50`, `1080i50`, `1080i59.94`. */
function frameRate(mode: string): number {
  const m = mode.match(/(\d{3,4})([ip])([\d.]+)/);
  if (!m) return 25;
  const r = Number(m[3]);
  const fps = r > 1000 ? r / 100 : r;
  return m[2] === "i" ? fps / 2 : fps;
}

/** Input outputs: delay picture and sound (0–10 s), changed live. */
function DelayControls({ o, onChanged }: { o: St2110Output; onChanged: () => void }) {
  const [draft, setDraft] = useState(() => (o.delay_ms / 1000).toString());
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => setDraft((o.delay_ms / 1000).toString()), [o.delay_ms]);

  const apply = async (sec: number) => {
    if (!Number.isFinite(sec) || sec < 0 || sec > 10) {
      setError("Delay is 0–10 s");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await setSt2110OutputDelay(o.device, sec * 1000);
      onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const d = o.delay;
  const state =
    o.delay_ms === 0
      ? "Off — passes the input straight through"
      : d?.filling
        ? `Filling — ${(d.buffered_ms / 1000).toFixed(1)} of ${(o.delay_ms / 1000).toFixed(1)} s buffered, holding the last picture`
        : `Delayed ${(o.delay_ms / 1000).toFixed(2)} s (${Math.round((o.delay_ms / 1000) * frameRate(o.video_format))} frames) · audio follows`;

  return (
    <div className="s2-sub">
      <div className="s2-field">
        <span>Delay</span>
        <div className="s2-delay">
          <div className="pe-seg" role="radiogroup" aria-label="Delay presets">
            {DELAY_PRESETS.map((p) => (
              <button
                key={p}
                type="button"
                role="radio"
                aria-checked={o.delay_ms === p * 1000}
                className={o.delay_ms === p * 1000 ? "on" : ""}
                disabled={busy}
                onClick={() => apply(p)}
              >
                <span>{p === 0 ? "Off" : `${p} s`}</span>
              </button>
            ))}
          </div>
          <form
            className="s2-delay-exact"
            onSubmit={(e) => {
              e.preventDefault();
              apply(Number(draft.replace(",", ".")));
            }}
          >
            <input value={draft} inputMode="decimal" aria-label="Delay in seconds" onChange={(e) => setDraft(e.target.value)} />
            <span className="s2-muted">s</span>
            <button type="submit" className="s2-btn sm" disabled={busy || Number(draft.replace(",", ".")) * 1000 === o.delay_ms}>
              Set
            </button>
          </form>
        </div>
      </div>
      <div className={`s2-small ${d?.filling ? "s2-warn" : "s2-muted"}`} style={{ marginTop: 6 }}>
        {state}
        {d && d.dropped > 0 ? <span className="s2-warn"> · {d.dropped} frames dropped</span> : null}
      </div>
      {error ? <div className="s2-err">{error}</div> : null}
    </div>
  );
}

const POSITIONS: { value: TcLoopPosition; label: string }[] = [
  { value: "bottom_left", label: "Bottom left" },
  { value: "bottom_right", label: "Bottom right" },
  { value: "top_left", label: "Top left" },
  { value: "top_right", label: "Top right" },
  { value: "center", label: "Center" },
];

/** The TC output burns time into one channel's picture, chosen here. */
function TcControls({ inputs }: { inputs: St2110ChannelInput[] }) {
  const { tcById } = useDashboard();
  const [error, setError] = useState<string | null>(null);
  const active = inputs.find((c) => tcById[c.id]?.enabled);
  const tc = active ? tcById[active.id] : undefined;
  const [port, setPort] = useState<string>("");
  useEffect(() => setPort(tc ? String(tc.udp_port) : ""), [tc?.udp_port, tc]);

  const run = (f: () => Promise<unknown>) => {
    setError(null);
    f().catch((e) => setError(e instanceof Error ? e.message : String(e)));
  };

  return (
    <div className="s2-sub">
      <div className="s2-grid2">
        <label className="s2-field">
          <span>Picture from</span>
          <select
            value={active?.id ?? ""}
            onChange={(e) => {
              const id = Number(e.target.value);
              if (id) run(() => updateTcLoop(id, { enabled: true }));
              else if (active) run(() => updateTcLoop(active.id, { enabled: false }));
            }}
          >
            <option value="">— none (clean) —</option>
            {inputs.map((c) => (
              <option key={c.id} value={c.id}>
                {c.input} · {c.name}
              </option>
            ))}
          </select>
        </label>
        <label className="s2-field">
          <span>Time</span>
          <select
            value={tc?.source ?? "tod"}
            disabled={!active}
            onChange={(e) => active && run(() => updateTcLoop(active.id, { source: e.target.value as "tod" | "external" }))}
          >
            <option value="tod">Time of day</option>
            <option value="external">External (UDP)</option>
          </select>
        </label>
        <label className="s2-field">
          <span>Position</span>
          <select
            value={tc?.position ?? "bottom_left"}
            disabled={!active}
            onChange={(e) => active && run(() => updateTcLoop(active.id, { position: e.target.value as TcLoopPosition }))}
          >
            {POSITIONS.map((p) => (
              <option key={p.value} value={p.value}>
                {p.label}
              </option>
            ))}
          </select>
        </label>
        {tc?.source === "external" ? (
          <label className="s2-field">
            <span>UDP port</span>
            <input
              value={port}
              inputMode="numeric"
              onChange={(e) => setPort(e.target.value)}
              onBlur={() => {
                const p = Number(port);
                if (active && p > 0 && p < 65536 && p !== tc.udp_port) run(() => updateTcLoop(active.id, { udp_port: p }));
              }}
            />
          </label>
        ) : null}
      </div>
      {tc?.error ? <div className="s2-err">{tc.error}</div> : null}
      {error ? <div className="s2-err">{error}</div> : null}
    </div>
  );
}

/** A player's playlist and transport: a sender's own player or a player module (`send` reaches it). */
export function PlaybackControls({
  pb,
  media,
  send,
  idle,
}: {
  pb: PlaybackStatus | null;
  media: PlayoutMediaItem[];
  send: (body: PlaybackCmd) => Promise<unknown>;
  /** Shown while there is no player. */
  idle: string;
}) {
  const { refresh } = useSt2110();
  const [list, setList] = useState<string[]>([]);
  const [looping, setLooping] = useState(false);
  const [edited, setEdited] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Follow what is playing until the list is edited here.
  const playingIds = (pb?.items ?? []).map((i) => i.id).join(",");
  useEffect(() => {
    if (!edited) {
      setList(playingIds ? playingIds.split(",") : []);
      setLooping(pb?.looping ?? false);
    }
  }, [playingIds, pb?.looping, edited]);

  const cmd = (body: PlaybackCmd) => {
    setError(null);
    send(body)
      .then(() => {
        if (body.cmd === "play") setEdited(false);
        refresh();
      })
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  };

  const nameOf = (id: string) => media.find((m) => m.id === id)?.name ?? pb?.items.find((i) => i.id === id)?.name ?? id;
  const edit = (next: string[]) => {
    setEdited(true);
    setList(next);
  };
  const move = (i: number, d: number) => {
    const j = i + d;
    if (j < 0 || j >= list.length) return;
    const n = [...list];
    [n[i], n[j]] = [n[j], n[i]];
    edit(n);
  };

  if (!pb) {
    return <div className="s2-sub s2-muted">{idle}</div>;
  }
  const current = pb.index != null ? pb.items[pb.index] : undefined;
  const pct = pb.duration_s && pb.position_s != null ? Math.min(100, (pb.position_s / pb.duration_s) * 100) : 0;

  return (
    <div className="s2-sub">
      <div className="s2-now">
        <span className={`s2-chip ${pb.state === "playing" ? "ok" : pb.state === "error" ? "none" : "unrouted"}`}>{pb.state}</span>
        <span className="s2-now-name">{current?.name ?? "—"}</span>
        <span className="s2-mono s2-muted">
          {fmtDuration(pb.position_s)} / {fmtDuration(pb.duration_s)}
        </span>
      </div>
      <div className="s2-progress">
        <span style={{ width: `${pct}%` }} />
      </div>
      <div className="s2-row">
        <button type="button" className="s2-btn primary" disabled={!list.length} onClick={() => cmd({ cmd: "play", media: list, loop: looping })}>
          <i className="fa-solid fa-play" aria-hidden /> Play list
        </button>
        {pb.state === "paused" ? (
          <button type="button" className="s2-btn" onClick={() => cmd({ cmd: "resume" })}>
            <i className="fa-solid fa-play" aria-hidden /> Resume
          </button>
        ) : (
          <button type="button" className="s2-btn" disabled={pb.state !== "playing"} onClick={() => cmd({ cmd: "pause" })}>
            <i className="fa-solid fa-pause" aria-hidden /> Pause
          </button>
        )}
        <button type="button" className="s2-btn" disabled={pb.state === "stopped"} onClick={() => cmd({ cmd: "next" })}>
          <i className="fa-solid fa-forward-step" aria-hidden /> Next
        </button>
        <button type="button" className="s2-btn" disabled={pb.state === "stopped"} onClick={() => cmd({ cmd: "stop" })}>
          <i className="fa-solid fa-stop" aria-hidden /> Stop
        </button>
        <label className="s2-check">
          <input
            type="checkbox"
            checked={looping}
            onChange={(e) => {
              setEdited(true);
              setLooping(e.target.checked);
            }}
          />{" "}
          Loop
        </label>
      </div>
      <ol className="s2-playlist">
        {list.map((id, i) => {
          const isCurrent = !edited && pb.index === i && pb.state !== "stopped";
          return (
            <li key={`${id}-${i}`} className={isCurrent ? "current" : undefined}>
              <button
                type="button"
                className="s2-link s2-pl-name"
                title="Play from here"
                onClick={() => (edited ? cmd({ cmd: "play", media: list, index: i, loop: looping }) : cmd({ cmd: "jump", index: i }))}
              >
                {nameOf(id)}
              </button>
              <button type="button" className="s2-icon-btn sm" onClick={() => move(i, -1)} aria-label="Up">
                <i className="fa-solid fa-chevron-up" aria-hidden />
              </button>
              <button type="button" className="s2-icon-btn sm" onClick={() => move(i, 1)} aria-label="Down">
                <i className="fa-solid fa-chevron-down" aria-hidden />
              </button>
              <button type="button" className="s2-icon-btn sm" onClick={() => edit(list.filter((_, k) => k !== i))} aria-label="Remove">
                <i className="fa-solid fa-xmark" aria-hidden />
              </button>
            </li>
          );
        })}
      </ol>
      <select
        className="s2-add"
        value=""
        onChange={(e) => {
          if (e.target.value) edit([...list, e.target.value]);
        }}
      >
        <option value="">+ Add file…</option>
        {media.map((m) => (
          <option key={m.id} value={m.id}>
            {m.name}
          </option>
        ))}
      </select>
      {edited ? <div className="s2-muted s2-small">List changed: press Play list to use it.</div> : null}
      {pb.error ? <div className="s2-err">{pb.error}</div> : null}
      {error ? <div className="s2-err">{error}</div> : null}
    </div>
  );
}
