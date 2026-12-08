"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import { deletePlayoutMedia, fetchPlayoutMedia, sendPlaybackCmd, uploadPlayoutMedia, type PlayoutMediaItem } from "@/lib/api";
import { useSt2110 } from "./useSt2110";

function fmtSize(b: number): string {
  if (b >= 1e9) return `${(b / 1e9).toFixed(1)} GB`;
  if (b >= 1e6) return `${(b / 1e6).toFixed(0)} MB`;
  return `${(b / 1e3).toFixed(0)} kB`;
}

/** The file library playback outputs play from. */
export default function MediaView() {
  const { outputs, refresh } = useSt2110();
  const [items, setItems] = useState<PlayoutMediaItem[]>([]);
  const [uploading, setUploading] = useState<string[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [drag, setDrag] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const players = (outputs?.outputs ?? []).filter((o) => o.source === "playback");

  const load = useCallback(() => {
    fetchPlayoutMedia()
      .then((m) => setItems([...m].sort((a, b) => b.created_at.localeCompare(a.created_at))))
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, []);
  useEffect(load, [load]);

  const changed = () => {
    load();
    window.dispatchEvent(new Event("roc-library-changed"));
  };

  const upload = async (files: FileList | File[]) => {
    setError(null);
    for (const f of Array.from(files)) {
      setUploading((u) => [...u, f.name]);
      try {
        await uploadPlayoutMedia(f);
      } catch (e) {
        setError(`${f.name}: ${e instanceof Error ? e.message : String(e)}`);
      } finally {
        setUploading((u) => u.filter((n) => n !== f.name));
      }
    }
    changed();
  };

  const remove = async (m: PlayoutMediaItem) => {
    if (!window.confirm(`Delete ${m.name}?`)) return;
    try {
      await deletePlayoutMedia(m.id);
      changed();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const play = async (device: number, m: PlayoutMediaItem) => {
    setError(null);
    try {
      await sendPlaybackCmd(device, { cmd: "play", media: [m.id] });
      refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  return (
    <section>
      <div
        className={`s2-drop${drag ? " over" : ""}`}
        onDragOver={(e) => {
          e.preventDefault();
          setDrag(true);
        }}
        onDragLeave={() => setDrag(false)}
        onDrop={(e) => {
          e.preventDefault();
          setDrag(false);
          if (e.dataTransfer.files.length) upload(e.dataTransfer.files);
        }}
        onClick={() => input.current?.click()}
        role="button"
        tabIndex={0}
      >
        <i className="fa-solid fa-cloud-arrow-up" aria-hidden /> Drop video files here or click to upload
        <input
          ref={input}
          type="file"
          accept="video/*,.mxf,.mov,.mp4,.mkv,.ts"
          multiple
          hidden
          onChange={(e) => {
            if (e.target.files?.length) upload(e.target.files);
            e.target.value = "";
          }}
        />
      </div>
      {uploading.map((n) => (
        <div key={n} className="s2-muted">
          <i className="fa-solid fa-spinner fa-spin" aria-hidden /> Uploading {n}…
        </div>
      ))}
      {error ? <div className="s2-err">{error}</div> : null}

      <table className="s2-table">
        <thead>
          <tr>
            <th>File</th>
            <th className="num">Size</th>
            <th>Uploaded</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {items.map((m) => (
            <tr key={m.id}>
              <td>{m.name}</td>
              <td className="num">{fmtSize(m.size)}</td>
              <td className="s2-muted">{new Date(m.created_at).toLocaleString("sv-SE", { dateStyle: "short", timeStyle: "short" })}</td>
              <td className="s2-actions">
                {players.map((p) => (
                  <button key={p.device} type="button" className="s2-btn sm" onClick={() => play(p.device, m)} title={`Play now on TX ${p.device}`}>
                    <i className="fa-solid fa-play" aria-hidden /> TX {p.device}
                  </button>
                ))}
                <button type="button" className="s2-icon-btn sm" onClick={() => remove(m)} aria-label={`Delete ${m.name}`}>
                  <i className="fa-solid fa-trash" aria-hidden />
                </button>
              </td>
            </tr>
          ))}
          {!items.length ? (
            <tr>
              <td colSpan={4} className="s2-muted">
                No files yet.
              </td>
            </tr>
          ) : null}
        </tbody>
      </table>
    </section>
  );
}
