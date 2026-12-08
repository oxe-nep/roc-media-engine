"use client";

import { useEffect, useRef, useState } from "react";
import WebRtcPreviewPlayer from "@/components/WebRtcPreviewPlayer";
import { useDashboard } from "@/hooks/useDashboard";
import {
  setRecordingName,
  startHqRecording,
  startProxyRecording,
  startStream,
  stopHqRecording,
  stopProxyRecording,
  isCaptureOn,
  type St2110ChannelInput,
} from "@/lib/api";
import { fmtDuration, inputStream, signalOf, useSt2110 } from "./useSt2110";

/** Side panel for one channel: live preview, recording, receive state. */
export default function InputPanel({ ch, onClose }: { ch: St2110ChannelInput; onClose: () => void }) {
  const { status } = useSt2110();
  const { streams, recordings } = useDashboard();
  const stream = streams.find((s) => s.id === ch.id);
  const rec = recordings[ch.id];
  const rx = inputStream(status, ch.input);
  const sig = signalOf(rx);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [preview, setPreview] = useState(false);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onCloseRef.current();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // A different channel: start without the preview again.
  useEffect(() => setPreview(false), [ch.id]);

  const run = async (f: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await f();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const encodeOn = stream ? isCaptureOn(stream.status) : false;
  const hq = rec?.hq?.status === "recording";
  const proxy = rec?.proxy?.status === "recording";

  return (
    <aside className="s2-panel" role="dialog" aria-label={`Channel ${ch.id}`}>
      <header className="s2-panel-head">
        <div>
          <div className="s2-panel-title">
            <span className="s2-tile-num">{ch.id}</span> {rec?.name || ch.name}
          </div>
          <div className="s2-muted">
            {ch.input != null ? `ST 2110 input ${ch.input}` : "Not on an ST 2110 input"}
            {rx ? ` · ${rx.format}` : ""}
          </div>
        </div>
        <button type="button" className="s2-icon-btn" onClick={onClose} aria-label="Close">
          <i className="fa-solid fa-xmark" aria-hidden />
        </button>
      </header>

      <div className="s2-panel-body">
        <div className="s2-preview">
          {preview && encodeOn ? (
            <WebRtcPreviewPlayer channelId={ch.id} channelName={rec?.name || ch.name} variant="modal" onClose={() => setPreview(false)} />
          ) : (
            <div className="s2-preview-off">
              {!encodeOn ? (
                <>
                  <p>The encoder for this channel is off.</p>
                  <button type="button" className="s2-btn" disabled={busy} onClick={() => run(() => startStream(ch.id))}>
                    Start encoder
                  </button>
                </>
              ) : (
                <button type="button" className="s2-btn primary" onClick={() => setPreview(true)}>
                  <i className="fa-solid fa-play" aria-hidden /> Live preview with sound
                </button>
              )}
            </div>
          )}
        </div>

        {encodeOn ? (
          <div className="s2-muted s2-small" style={{ marginTop: 6 }}>
            Live encoder: {stream?.live_encode ? "running" : "idle (starts with preview, proxy REC or SRT)"}
          </div>
        ) : null}

        <h4 className="s2-h">Recording</h4>
        <NameField id={ch.id} value={rec?.name ?? ""} />
        <div className="s2-row">
          <RecButton
            label="HQ"
            on={hq}
            elapsed={rec?.hq?.elapsed_sec}
            disabled={busy}
            onClick={() => run(() => (hq ? stopHqRecording(ch.id) : startHqRecording(ch.id)))}
          />
          <RecButton
            label="Proxy"
            on={proxy}
            elapsed={rec?.proxy?.elapsed_sec}
            disabled={busy || (!proxy && !encodeOn)}
            title={!encodeOn ? "Proxy recording needs the encoder" : undefined}
            onClick={() => run(() => (proxy ? stopProxyRecording(ch.id) : startProxyRecording(ch.id)))}
          />
        </div>
        {rec?.hq?.file_path && hq ? <div className="s2-muted s2-path">{rec.hq.file_path}</div> : null}
        {rec?.proxy?.file_path && proxy ? <div className="s2-muted s2-path">{rec.proxy.file_path}</div> : null}
        <button type="button" className="s2-link s2-small" onClick={() => window.dispatchEvent(new Event("roc-open-library"))}>
          <i className="fa-solid fa-folder-open" aria-hidden /> Browse recordings
        </button>

        <h4 className="s2-h">Signal</h4>
        <dl className="s2-dl">
          <dt>State</dt>
          <dd>
            <span className={`s2-dot ${sig.state}`} /> {sig.label}
          </dd>
          {rx ? (
            <>
              <dt>Rate</dt>
              <dd>{rx.status.units_per_sec.toFixed(2)} fps</dd>
              <dt>Latency</dt>
              <dd>{rx.status.stats?.latency_ms ? `${rx.status.stats.latency_ms.avg.toFixed(1)} ms` : "—"}</dd>
              <dt>Legs</dt>
              <dd>
                {rx.legs.map((l, i) => (
                  <div key={i}>
                    {["Red", "Blue"][i] ?? i}: {l ? `${l.group}:${l.port}` : "not routed"}
                  </div>
                ))}
              </dd>
            </>
          ) : null}
          {stream?.error ? (
            <>
              <dt>Error</dt>
              <dd className="s2-err">{stream.error}</dd>
            </>
          ) : null}
        </dl>
        {error ? <div className="s2-err">{error}</div> : null}
      </div>
    </aside>
  );
}

function RecButton(props: {
  label: string;
  on: boolean;
  elapsed?: number;
  disabled?: boolean;
  title?: string;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      className={`s2-btn rec${props.on ? " on" : ""}`}
      disabled={props.disabled}
      title={props.title}
      onClick={props.onClick}
    >
      <i className={`fa-solid ${props.on ? "fa-stop" : "fa-circle"}`} aria-hidden /> {props.on ? "Stop" : "REC"} {props.label}
      {props.on ? <span className="s2-mono"> {fmtDuration(props.elapsed)}</span> : null}
    </button>
  );
}

function NameField({ id, value }: { id: number; value: string }) {
  const [draft, setDraft] = useState(value);
  useEffect(() => setDraft(value), [value, id]);
  const save = () => {
    if (draft.trim() !== value) setRecordingName(id, draft.trim()).catch(() => setDraft(value));
  };
  return (
    <label className="s2-field">
      <span>Name</span>
      <input
        value={draft}
        onChange={(e) => setDraft(e.target.value)}
        onBlur={save}
        onKeyDown={(e) => e.key === "Enter" && (e.target as HTMLInputElement).blur()}
        placeholder="Recording name"
      />
    </label>
  );
}
