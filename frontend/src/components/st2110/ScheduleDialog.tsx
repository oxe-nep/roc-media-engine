"use client";

import { useEffect, useMemo, useState } from "react";
import { clearRecordingSchedule, setRecordingSchedule, type RecordingInfo } from "@/lib/api";

const pad = (n: number) => String(n).padStart(2, "0");
function toLocalInput(d: Date): string {
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

export function fmtTime(iso?: string): string {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "";
  const today = new Date();
  const sameDay = d.toDateString() === today.toDateString();
  const time = d.toLocaleTimeString("sv-SE", { hour: "2-digit", minute: "2-digit" });
  return sameDay ? time : `${d.toLocaleDateString("sv-SE", { month: "short", day: "numeric" })} ${time}`;
}

/** Arm (or clear) a start/stop schedule on one or more channels. */
export default function ScheduleDialog(props: {
  ids: number[];
  names: Record<number, string>;
  recordings: Record<number, RecordingInfo>;
  onClose: () => void;
}) {
  const { ids, names, recordings, onClose } = props;
  // Start from an existing schedule when all selected channels share it.
  const existing = useMemo(() => {
    const s = ids.map((id) => recordings[id]?.schedule);
    const first = s[0];
    return first && s.every((x) => x && x.start_at === first.start_at && x.stop_at === first.stop_at) ? first : undefined;
  }, [ids, recordings]);
  const [start, setStart] = useState("");
  const [stop, setStop] = useState("");
  const [hq, setHq] = useState(true);
  const [proxy, setProxy] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (existing) {
      setStart(toLocalInput(new Date(existing.start_at)));
      setStop(toLocalInput(new Date(existing.stop_at)));
      setHq(existing.arm_hq ?? true);
      setProxy(existing.arm_proxy ?? false);
    } else {
      const s = new Date();
      s.setSeconds(0, 0);
      s.setMinutes(s.getMinutes() + 5);
      const e = new Date(s.getTime() + 2 * 3600_000);
      setStart(toLocalInput(s));
      setStop(toLocalInput(e));
    }
  }, [existing]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  const forAll = async (f: (id: number) => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    const failed: string[] = [];
    for (const id of ids) {
      try {
        await f(id);
      } catch (e) {
        failed.push(`${names[id] ?? id}: ${e instanceof Error ? e.message : String(e)}`);
      }
    }
    setBusy(false);
    if (failed.length) setError(failed.join("\n"));
    else onClose();
  };

  const arm = () => {
    const a = new Date(start);
    const b = new Date(stop);
    if (Number.isNaN(a.getTime()) || Number.isNaN(b.getTime())) return setError("Set both start and stop.");
    if (b <= a) return setError("Stop must be after start.");
    if (!hq && !proxy) return setError("Arm HQ and/or proxy.");
    forAll((id) => setRecordingSchedule(id, a.toISOString(), b.toISOString(), { arm_hq: hq, arm_proxy: proxy }));
  };

  const hours = (() => {
    const ms = new Date(stop).getTime() - new Date(start).getTime();
    if (!Number.isFinite(ms) || ms <= 0) return "";
    const m = Math.round(ms / 60000);
    return `${Math.floor(m / 60)} h ${m % 60} min`;
  })();

  return (
    <div className="modal-backdrop" onClick={onClose} role="presentation">
      <div className="s2-dialog" onClick={(e) => e.stopPropagation()} role="dialog" aria-label="Schedule recording">
        <h3>Schedule recording</h3>
        <div className="s2-muted s2-small">
          {ids.length === 1 ? names[ids[0]] : `${ids.length} channels: ${ids.map((id) => names[id] ?? id).join(", ")}`}
        </div>
        <div className="s2-grid2">
          <label className="s2-field">
            <span>Start</span>
            <input type="datetime-local" value={start} onChange={(e) => setStart(e.target.value)} />
          </label>
          <label className="s2-field">
            <span>Stop {hours ? `· ${hours}` : ""}</span>
            <input type="datetime-local" value={stop} onChange={(e) => setStop(e.target.value)} />
          </label>
        </div>
        <div className="s2-row">
          <label className="s2-check">
            <input type="checkbox" checked={hq} onChange={(e) => setHq(e.target.checked)} /> HQ
          </label>
          <label className="s2-check">
            <input type="checkbox" checked={proxy} onChange={(e) => setProxy(e.target.checked)} /> Proxy
          </label>
        </div>
        {error ? <pre className="s2-err">{error}</pre> : null}
        <div className="s2-row s2-dialog-actions">
          {ids.some((id) => recordings[id]?.schedule) ? (
            <button type="button" className="s2-btn danger" disabled={busy} onClick={() => forAll((id) => clearRecordingSchedule(id))}>
              Clear schedule
            </button>
          ) : null}
          <span style={{ flex: 1 }} />
          <button type="button" className="s2-btn" onClick={onClose}>
            Cancel
          </button>
          <button type="button" className="s2-btn primary" disabled={busy} onClick={arm}>
            <i className="fa-regular fa-clock" aria-hidden /> Arm
          </button>
        </div>
      </div>
    </div>
  );
}
