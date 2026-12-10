"use client";

import { useState } from "react";
import { MV_MAX, mvInputs, mvResize, mvSource, type MvSpec } from "./useSt2110";

const GRIDS: [number, number][] = [
  [1, 1],
  [2, 2],
  [3, 3],
  [4, 4],
];

/**
 * Multiviewer settings: grid, the input of every tile, and which input's
 * sound goes with the picture. `onApply` gets the new spec; with `onAir` set,
 * applying asks once more first (the output changes on air).
 */
export default function MvEditor({
  spec,
  inputs,
  names,
  onApply,
  onAir,
  applyLabel = "Apply",
}: {
  spec: MvSpec | null;
  inputs: number[];
  names: Map<number, string>;
  onApply: (s: MvSpec) => Promise<unknown>;
  onAir?: string;
  applyLabel?: string;
}) {
  const initial = spec ?? { cols: 2, rows: 2, tiles: [0, 0, 0, 0], audio: 0 };
  const [draft, setDraft] = useState<MvSpec>(initial);
  const [fillFrom, setFillFrom] = useState<number>(inputs[0] ?? 1);
  const [ask, setAsk] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const shown = mvInputs(draft);
  const dirty = !spec || mvSource(draft) !== mvSource(spec);
  const label = (n: number) => {
    const name = names.get(n);
    return name && name !== `RX ${n}` ? `RX ${n} · ${name}` : `RX ${n}`;
  };

  const setTile = (i: number, v: number) => {
    const tiles = draft.tiles.map((t, k) => (k === i ? v : t));
    setDraft(mvResize({ ...draft, tiles, audio: draft.audio || v }, draft.cols, draft.rows));
  };
  const fill = () => {
    const from = inputs.filter((n) => n >= fillFrom).slice(0, draft.cols * draft.rows);
    setDraft(mvResize({ ...draft, tiles: from, audio: from[0] ?? 0 }, draft.cols, draft.rows));
  };
  const apply = async () => {
    setBusy(true);
    setError(null);
    try {
      await onApply(draft);
      setAsk(false);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <section className="s2-gsec">
        <h4>Grid</h4>
        <div className="s2-gactions start">
          {GRIDS.map(([c, r]) => (
            <button
              key={`${c}x${r}`}
              type="button"
              className={`s2-btn sm${draft.cols === c && draft.rows === r ? " primary" : ""}`}
              onClick={() => setDraft(mvResize(draft, c, r))}
            >
              {c}×{r}
            </button>
          ))}
          <span className="s2-graph-sep" />
          <select className="s2-ginput narrow" value={draft.cols} onChange={(e) => setDraft(mvResize(draft, Number(e.target.value), draft.rows))} aria-label="Columns">
            {Array.from({ length: MV_MAX }, (_, i) => i + 1).map((n) => (
              <option key={n} value={n}>
                {n}
              </option>
            ))}
          </select>
          <span className="s2-muted">×</span>
          <select className="s2-ginput narrow" value={draft.rows} onChange={(e) => setDraft(mvResize(draft, draft.cols, Number(e.target.value)))} aria-label="Rows">
            {Array.from({ length: MV_MAX }, (_, i) => i + 1).map((n) => (
              <option key={n} value={n}>
                {n}
              </option>
            ))}
          </select>
        </div>
      </section>

      <section className="s2-gsec">
        <h4>Tiles</h4>
        <div className="s2-mv-grid" style={{ gridTemplateColumns: `repeat(${draft.cols}, 1fr)` }}>
          {draft.tiles.map((t, i) => (
            <label key={i} className={`s2-mv-tile${t > 0 ? " on" : ""}${t > 0 && t === draft.audio ? " audio" : ""}`}>
              <span className="s2-mv-idx">
                {i + 1}
                {t > 0 && t === draft.audio ? <i className="fa-solid fa-volume-high" aria-label="sound" /> : null}
              </span>
              <select value={t} onChange={(e) => setTile(i, Number(e.target.value))}>
                <option value={0}>—</option>
                {inputs.map((n) => (
                  <option key={n} value={n}>
                    {label(n)}
                  </option>
                ))}
              </select>
            </label>
          ))}
        </div>
        <div className="s2-gactions start">
          <span className="s2-muted">fill from</span>
          <select className="s2-ginput" value={fillFrom} onChange={(e) => setFillFrom(Number(e.target.value))}>
            {inputs.map((n) => (
              <option key={n} value={n}>
                RX {n}
              </option>
            ))}
          </select>
          <button type="button" className="s2-btn sm" onClick={fill}>
            Fill
          </button>
          <button type="button" className="s2-btn sm" onClick={() => setDraft({ ...draft, tiles: draft.tiles.map(() => 0), audio: 0 })}>
            Clear
          </button>
        </div>
      </section>

      <section className="s2-gsec">
        <h4>Sound</h4>
        <div className="s2-gactions start">
          <select className="s2-ginput wide" value={draft.audio} disabled={!shown.length} onChange={(e) => setDraft({ ...draft, audio: Number(e.target.value) })}>
            {shown.length ? null : <option value={0}>no input</option>}
            {shown.map((n) => (
              <option key={n} value={n}>
                {label(n)}
              </option>
            ))}
          </select>
        </div>
      </section>

      <section className="s2-gsec">
        <code className="s2-mv-src">{shown.length ? mvSource(draft) : "—"}</code>
        {ask && onAir ? (
          <div className="s2-gconfirm">
            <span className="s2-muted">{onAir}</span>
            <div className="s2-gactions start">
              <button type="button" className="s2-btn sm primary" disabled={busy} onClick={apply}>
                {applyLabel}
              </button>
              <button type="button" className="s2-btn sm" disabled={busy} onClick={() => setAsk(false)}>
                Back
              </button>
            </div>
          </div>
        ) : (
          <div className="s2-gactions start">
            <button
              type="button"
              className="s2-btn sm primary"
              disabled={busy || !dirty || shown.length === 0}
              onClick={() => (onAir ? setAsk(true) : apply())}
            >
              {applyLabel}
              {onAir ? "…" : ""}
            </button>
            {dirty && spec ? (
              <button type="button" className="s2-btn sm" disabled={busy} onClick={() => spec && setDraft(spec)}>
                Revert
              </button>
            ) : null}
          </div>
        )}
        {error ? <div className="s2-err">{error}</div> : null}
      </section>
    </>
  );
}
