"use client";

import { useCallback, useEffect, useMemo, useState } from "react";
import {
  createEncodePreset,
  deleteEncodePreset,
  fetchEncodePresets,
  fetchSystemMetrics,
  updateEncodePreset,
  type EncodePreset,
  type PresetUsers,
} from "@/lib/api";
import { useBodyScrollLock } from "@/hooks/useBodyScrollLock";
import { isProxyPreset, isRecPreset, type PresetEditorKind } from "@/lib/presetRoles";

/* ------------------------------------------------------------------ codec families */

type Family = "h264" | "hevc" | "dnxhd" | "prores";

const FAMILIES: Record<PresetEditorKind, { id: Family; label: string; sub: string }[]> = {
  proxy: [
    { id: "h264", label: "H.264", sub: "NVENC · widest compatibility" },
    { id: "hevc", label: "HEVC", sub: "NVENC · ~30 % smaller" },
  ],
  rec: [
    { id: "dnxhd", label: "DNxHD", sub: "MXF OP1a · Avid" },
    { id: "prores", label: "ProRes", sub: "QuickTime MOV" },
  ],
};

const CODEC_ID: Record<Family, string> = {
  h264: "h264_nvenc",
  hevc: "hevc_nvenc",
  dnxhd: "dnxhd",
  prores: "prores",
};

function familyOf(codec: string): Family {
  const c = codec.toLowerCase();
  if (c.includes("dnx")) return "dnxhd";
  if (c.includes("prores")) return "prores";
  if (c.includes("265") || c.includes("hevc")) return "hevc";
  return "h264";
}

const FAMILY_TITLE: Record<Family, string> = {
  h264: "H.264 · MP4",
  hevc: "HEVC · MP4",
  dnxhd: "DNxHD · MXF",
  prores: "ProRes · MOV",
};

/* ------------------------------------------------------------------ mezz classes */

type Variant = { id: string; label: string; note: string; i50: number; p50: number; tag?: string };

/** DNxHD class: bitrate per signal (Mbit/s) at 1080i50 and 1080p50. */
const DNXHD: Variant[] = [
  { id: "sq", label: "SQ", note: "8-bit", i50: 120, p50: 240 },
  { id: "hq", label: "HQ", note: "8-bit", i50: 185, p50: 365 },
  { id: "hqx", label: "HQX", note: "10-bit · needs a 10-bit source", i50: 185, p50: 365, tag: "x" },
];

/** ProRes 422 profiles: Apple target rates (Mbit/s) at 1920×1080 25 and 50 fps. */
const PRORES: Variant[] = [
  { id: "proxy", label: "Proxy", note: "10-bit", i50: 38, p50: 76 },
  { id: "lt", label: "LT", note: "10-bit", i50: 85, p50: 170 },
  { id: "standard", label: "422", note: "10-bit", i50: 122, p50: 245 },
  { id: "hq", label: "HQ", note: "10-bit", i50: 184, p50: 367 },
];

function dnxClass(preset: string): string {
  const p = preset.toLowerCase();
  if (p.includes("hqx")) return "hqx";
  if (p.includes("hq")) return "hq";
  return "sq";
}

function proresProfile(preset: string): string {
  const p = preset.toLowerCase();
  if (p.includes("proxy")) return "proxy";
  if (p === "lt" || p.endsWith("_lt")) return "lt";
  if (p === "hq" || p.endsWith("_hq")) return "hq";
  return "standard";
}

function variantOf(p: Pick<EncodePreset, "video_codec" | "video_preset">): Variant | null {
  const f = familyOf(p.video_codec);
  if (f === "dnxhd") return DNXHD.find((v) => v.id === dnxClass(p.video_preset)) ?? DNXHD[1];
  if (f === "prores") return PRORES.find((v) => v.id === proresProfile(p.video_preset)) ?? PRORES[2];
  return null;
}

/** 16 mono tracks, 24-bit / 48 kHz. */
const MEZZ_AUDIO_MBPS = (16 * 24 * 48000) / 1e6;

/* ------------------------------------------------------------------ NVENC options */

const NVENC_SPEED = [
  { id: "p1", label: "p1 · fastest" },
  { id: "p2", label: "p2" },
  { id: "p3", label: "p3" },
  { id: "p4", label: "p4 · balanced" },
  { id: "p5", label: "p5" },
  { id: "p6", label: "p6" },
  { id: "p7", label: "p7 · best quality" },
];

const GOPS = [
  { v: 25, label: "0.5 s" },
  { v: 50, label: "1 s" },
  { v: 100, label: "2 s" },
];

const AUDIO_CH = [
  { v: 2, label: "2 ch", sub: "1 stereo AAC" },
  { v: 4, label: "4 ch", sub: "2 stereo AAC" },
  { v: 8, label: "8 ch", sub: "4 stereo AAC" },
];

const AUDIO_KBPS = [96, 128, 160, 192, 256, 320];

/* ------------------------------------------------------------------ helpers */

function mbpsOf(raw: string | undefined | null): number | null {
  const m = (raw ?? "").trim().toLowerCase().match(/^([\d.]+)\s*([kmg])?$/);
  if (!m) return null;
  const n = Number(m[1]);
  if (!Number.isFinite(n) || n <= 0) return null;
  return m[2] === "k" ? n / 1000 : m[2] === "g" ? n * 1000 : m[2] === "m" ? n : n / 1e6;
}

function rate(mbps: number): string {
  return Number.isInteger(mbps) ? `${mbps}M` : `${Math.round(mbps * 1000)}k`;
}

function nvencRates(mbps: number): Pick<EncodePreset, "video_bitrate" | "video_maxrate" | "video_bufsize"> {
  return { video_bitrate: rate(mbps), video_maxrate: rate(Math.round(mbps * 12) / 10), video_bufsize: rate(mbps * 2) };
}

function pairs(ch: number): number {
  return ch >= 8 ? 4 : ch >= 4 ? 2 : 1;
}

function slugify(label: string): string {
  return label
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "_")
    .replace(/^_+|_+$/g, "")
    .slice(0, 32);
}

/** `[1,2,3,5]` → `1–3, 5`. */
export function idRanges(ids: number[]): string {
  const s = [...ids].sort((a, b) => a - b);
  const out: string[] = [];
  for (let i = 0; i < s.length; ) {
    let j = i;
    while (j + 1 < s.length && s[j + 1] === s[j] + 1) j++;
    out.push(j > i ? `${s[i]}–${s[j]}` : `${s[i]}`);
    i = j + 1;
  }
  return out.join(", ");
}

function usageChips(u?: PresetUsers) {
  if (!u) return [];
  const chips: { k: string; text: string }[] = [];
  if (u.default) chips.push({ k: "def", text: "Default" });
  if (u.proxy.length) chips.push({ k: "proxy", text: `Proxy RX ${idRanges(u.proxy)}` });
  if (u.srt.length) chips.push({ k: "srt", text: `SRT RX ${idRanges(u.srt)}` });
  if (u.rec.length) chips.push({ k: "rec", text: `REC RX ${idRanges(u.rec)}` });
  return chips;
}

function inUse(u?: PresetUsers): boolean {
  return !!u && (u.default || u.proxy.length > 0 || u.srt.length > 0 || u.rec.length > 0);
}

function specLine(p: EncodePreset): string {
  const v = variantOf(p);
  if (v) return `${v.label} · ${v.note.split(" ·")[0]} · 16 mono PCM`;
  const n = pairs(p.audio_channels);
  return `${p.video_bitrate} · ${p.audio_channels <= 2 ? 2 : n * 2} ch · ${n}× AAC ${p.audio_bitrate}`;
}

function blank(kind: PresetEditorKind): EncodePreset {
  if (kind === "rec") {
    return {
      id: "",
      label: "",
      video_codec: CODEC_ID.dnxhd,
      video_bitrate: "185M",
      video_maxrate: "",
      video_bufsize: "",
      video_preset: "hq",
      video_gop: 1,
      audio_bitrate: "384k",
      audio_channels: 16,
    };
  }
  return {
    id: "",
    label: "",
    video_codec: CODEC_ID.h264,
    ...nvencRates(8),
    video_preset: "p4",
    video_gop: 50,
    audio_bitrate: "192k",
    audio_channels: 2,
  };
}

/** Recording-volume free space, refreshed while the editor is open. */
function useFreeBytes(open: boolean): { free: number | null; path?: string } {
  const [state, setState] = useState<{ free: number | null; path?: string }>({ free: null });
  useEffect(() => {
    if (!open) return;
    let alive = true;
    const tick = () =>
      fetchSystemMetrics()
        .then((m) => alive && setState({ free: Math.max(0, m.disk_total_bytes - m.disk_used_bytes), path: m.disk_path }))
        .catch(() => {});
    tick();
    const t = window.setInterval(tick, 30000);
    return () => {
      alive = false;
      window.clearInterval(t);
    };
  }, [open]);
  return state;
}

function fmtHours(h: number): string {
  if (!Number.isFinite(h)) return "—";
  if (h >= 48) return `${Math.floor(h / 24)} d ${Math.round(h % 24)} h`;
  if (h >= 1) return `${Math.floor(h)} h ${String(Math.round((h % 1) * 60)).padStart(2, "0")} min`;
  return `${Math.round(h * 60)} min`;
}

/* ------------------------------------------------------------------ component */

type Props = {
  open: boolean;
  kind: PresetEditorKind;
  onClose?: () => void;
  onChanged?: () => void;
  /** Render inside Settings — no backdrop or modal chrome. */
  embedded?: boolean;
};

export default function EncodePresetsEditor({ open, kind, onClose, onChanged, embedded }: Props) {
  const [presets, setPresets] = useState<EncodePreset[]>([]);
  const [form, setForm] = useState<EncodePreset>(() => blank(kind));
  const [editingId, setEditingId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const disk = useFreeBytes(open);

  useBodyScrollLock(open && !embedded);

  const load = useCallback(async () => {
    try {
      setPresets(await fetchEncodePresets());
      setError(null);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    if (!open) return;
    load();
    setEditingId(null);
    setForm(blank(kind));
  }, [open, load, kind]);

  useEffect(() => {
    if (!open || embedded) return;
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && onClose?.();
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose, embedded]);

  const groups = useMemo(() => {
    const mine = presets.filter(kind === "proxy" ? isProxyPreset : isRecPreset);
    return FAMILIES[kind]
      .map((f) => ({
        family: f.id,
        items: mine.filter((p) => familyOf(p.video_codec) === f.id).sort((a, b) => a.label.localeCompare(b.label)),
      }))
      .filter((g) => g.items.length > 0);
  }, [presets, kind]);

  const editing = editingId ? presets.find((p) => p.id === editingId) : undefined;
  const family = familyOf(form.video_codec);
  const mezz = family === "dnxhd" || family === "prores";
  const variant = variantOf(form);
  const videoMbps = mbpsOf(form.video_bitrate) ?? 8;
  const audioPairs = pairs(form.audio_channels);
  const audioKbps = Math.round((mbpsOf(form.audio_bitrate) ?? 0.192) * 1000);

  if (!open) return null;

  const set = (patch: Partial<EncodePreset>) => setForm((f) => ({ ...f, ...patch }));

  const startNew = () => {
    setEditingId(null);
    setForm(blank(kind));
    setNotice(null);
    setError(null);
  };

  const startEdit = (p: EncodePreset) => {
    setEditingId(p.id);
    setForm({ ...p });
    setNotice(null);
    setError(null);
  };

  const duplicate = (p: EncodePreset) => {
    const label = `${p.label} copy`;
    setEditingId(null);
    setForm({ ...p, label, id: slugify(label), used_by: undefined });
    setNotice(`Copy of “${p.label}” — change it and create.`);
  };

  const setFamily = (f: Family) => {
    if (f === family) return;
    if (f === "dnxhd") set({ video_codec: CODEC_ID.dnxhd, video_preset: "hq", video_gop: 1 });
    else if (f === "prores") set({ video_codec: CODEC_ID.prores, video_preset: "standard", video_gop: 1 });
    else set({ video_codec: CODEC_ID[f] });
  };

  const save = async () => {
    setBusy(true);
    setError(null);
    try {
      const { used_by: _u, id, ...body } = form;
      const payload = {
        ...body,
        label: body.label.trim(),
        video_codec: CODEC_ID[family],
        video_preset: mezz ? (variant?.id ?? body.video_preset) : body.video_preset,
        ...(mezz ? { video_bitrate: `${variant?.i50 ?? 185}M`, video_maxrate: "", video_bufsize: "", video_gop: 1 } : {}),
      };
      if (!payload.label) throw new Error("Give the preset a name");
      if (editingId) {
        await updateEncodePreset(editingId, payload);
        setNotice(
          inUse(editing?.used_by)
            ? "Saved — channels using this preset have been restarted with it."
            : "Saved.",
        );
      } else {
        const newId = slugify(id || payload.label);
        if (!newId) throw new Error("The preset needs an id");
        await createEncodePreset({ ...payload, id: newId });
        setEditingId(newId);
        setForm((f) => ({ ...f, id: newId }));
        setNotice("Created.");
      }
      await load();
      onChanged?.();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const remove = async (p: EncodePreset) => {
    if (!window.confirm(`Delete preset “${p.label}”?`)) return;
    setBusy(true);
    try {
      await deleteEncodePreset(p.id);
      await load();
      onChanged?.();
      if (editingId === p.id) startNew();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  /* ---------------- output summary */

  const rows: { fmt: string; video: number; total: number }[] = mezz
    ? [
        { fmt: "1080i50", video: variant?.i50 ?? 0, total: (variant?.i50 ?? 0) + MEZZ_AUDIO_MBPS },
        { fmt: "1080p50", video: variant?.p50 ?? 0, total: (variant?.p50 ?? 0) + MEZZ_AUDIO_MBPS },
      ]
    : [{ fmt: "any format", video: videoMbps, total: videoMbps + (audioPairs * audioKbps) / 1000 }];
  const users = editing?.used_by;
  const nRec = Math.max(1, (kind === "proxy" ? users?.proxy.length : users?.rec.length) ?? 0);

  const summary = (
    <div className="pe-summary">
      <div className="pe-summary-head">Output</div>
      <dl className="pe-dl">
        <dt>File</dt>
        <dd>{mezz ? (family === "dnxhd" ? "MXF OP1a (.mxf)" : "QuickTime (.mov)") : "MP4 (.mp4)"}</dd>
        <dt>Video</dt>
        <dd>
          {family === "dnxhd"
            ? `DNxHD ${variant?.label} · ${variant?.id === "hqx" ? "10" : "8"}-bit 4:2:2 · intra · interlace kept`
            : family === "prores"
              ? `ProRes 422 ${variant?.label} · 10-bit 4:2:2 · intra · interlace kept`
              : `${family === "hevc" ? "HEVC" : "H.264"} NVENC · ${rate(videoMbps)} avg · GOP ${form.video_gop}`}
        </dd>
        <dt>Audio</dt>
        <dd>
          {mezz
            ? "16 mono PCM tracks · 24-bit 48 kHz"
            : `${audioPairs === 1 ? "1 stereo" : `${audioPairs} stereo`} AAC track${audioPairs > 1 ? "s" : ""} · ${audioKbps} kbit/s each (ch ${audioPairs * 2 === 2 ? "1–2" : `1–${audioPairs * 2}`})`}
        </dd>
        <dt>Timecode</dt>
        <dd>{mezz ? "Time of day (PTP), drop-frame at 29.97/59.94" : "—"}</dd>
      </dl>
      <table className="pe-rates">
        <thead>
          <tr>
            <th>Signal</th>
            <th>Video</th>
            <th>Total</th>
            <th>Per hour</th>
            <th>Fits on disk{nRec > 1 ? ` (×${nRec})` : ""}</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((r) => {
            const gbh = (r.total * 3600) / 8 / 1000;
            const hours = disk.free != null ? disk.free / ((r.total * 1e6 * nRec) / 8) / 3600 : NaN;
            return (
              <tr key={r.fmt}>
                <td>
                  {r.fmt}
                  {variant?.tag && r.fmt !== "any format" ? <span className="s2-muted"> ({Math.round(r.video)}{variant.tag})</span> : null}
                </td>
                <td className="s2-mono">{r.video.toFixed(r.video < 20 ? 1 : 0)} Mbit/s</td>
                <td className="s2-mono">{r.total.toFixed(r.total < 20 ? 1 : 0)} Mbit/s</td>
                <td className="s2-mono">{gbh.toFixed(gbh < 10 ? 1 : 0)} GB</td>
                <td className="s2-mono">{fmtHours(hours)}</td>
              </tr>
            );
          })}
        </tbody>
      </table>
      {disk.free != null ? (
        <p className="s2-small s2-muted">
          {(disk.free / 1e12).toFixed(2)} TB free{disk.path ? ` on ${disk.path}` : ""}
          {nRec > 1 ? ` · shared by the ${nRec} channels recording with this preset` : ""}
        </p>
      ) : null}
    </div>
  );

  /* ---------------- form */

  const seg = <T extends string | number>(
    value: T,
    options: { v: T; label: string; sub?: string; title?: string }[],
    onPick: (v: T) => void,
    cls = "",
  ) => (
    <div className={`pe-seg ${cls}`} role="radiogroup">
      {options.map((o) => (
        <button
          key={String(o.v)}
          type="button"
          role="radio"
          aria-checked={o.v === value}
          title={o.title}
          className={o.v === value ? "on" : ""}
          disabled={busy}
          onClick={() => onPick(o.v)}
        >
          <span>{o.label}</span>
          {o.sub ? <small>{o.sub}</small> : null}
        </button>
      ))}
    </div>
  );

  const speedOptions = NVENC_SPEED.some((s) => s.id === form.video_preset)
    ? NVENC_SPEED
    : [...NVENC_SPEED, { id: form.video_preset, label: `${form.video_preset} (current)` }];

  const formPanel = (
    <div className="pe-form">
      <div className="pe-form-head">
        <div>
          <div className="pe-form-title">{editing ? editing.label : "New preset"}</div>
          <div className="s2-small s2-muted">
            {editing ? (
              <>
                <span className="s2-mono">{editing.id}</span>
                {usageChips(editing.used_by).map((c) => (
                  <span key={c.k} className={`pe-use ${c.k}`}>
                    {c.text}
                  </span>
                ))}
              </>
            ) : kind === "proxy" ? (
              "Live encode for proxy REC and SRT"
            ) : (
              "HQ recording file"
            )}
          </div>
        </div>
        {editing ? (
          <div className="s2-row" style={{ marginTop: 0 }}>
            <button type="button" className="s2-btn sm" disabled={busy} onClick={() => duplicate(editing)}>
              Duplicate
            </button>
            <button
              type="button"
              className="s2-btn sm"
              disabled={busy || inUse(editing.used_by)}
              title={inUse(editing.used_by) ? "In use — move those channels to another preset first" : undefined}
              onClick={() => remove(editing)}
            >
              Delete
            </button>
          </div>
        ) : null}
      </div>

      <div className="pe-fields">
        <label className="s2-field">
          <span>Name</span>
          <input
            value={form.label}
            placeholder={kind === "proxy" ? "e.g. Proxy 6 Mbit" : "e.g. DNxHD HQX"}
            disabled={busy}
            onChange={(e) => set({ label: e.target.value, ...(editingId ? {} : { id: slugify(e.target.value) }) })}
          />
        </label>
        {!editingId ? (
          <label className="s2-field">
            <span>Id</span>
            <input className="s2-mono" value={form.id} disabled={busy} onChange={(e) => set({ id: slugify(e.target.value) })} />
          </label>
        ) : null}
      </div>

      <div className="pe-label">Codec</div>
      {seg(
        family,
        FAMILIES[kind].map((f) => ({ v: f.id, label: f.label, sub: f.sub })),
        setFamily,
        "wide",
      )}

      {mezz ? (
        <>
          <div className="pe-label">{family === "dnxhd" ? "Class" : "Profile"}</div>
          {seg(
            variant?.id ?? "",
            (family === "dnxhd" ? DNXHD : PRORES).map((v) => ({
              v: v.id,
              label: v.label,
              sub: `${v.i50}${v.tag ?? ""} / ${v.p50}${v.tag ?? ""}`,
              title: `${v.note} · ${v.i50} Mbit/s at 1080i50, ${v.p50} at 1080p50`,
            })),
            (id) => set({ video_preset: id }),
            "wide",
          )}
          <p className="pe-hint">
            {variant?.note}. Bitrate follows the incoming signal (shown as 1080i50 / 1080p50). Audio is always all 16 channels as
            mono tracks; timecode is time of day.
          </p>
        </>
      ) : (
        <>
          <div className="pe-label">
            Video bitrate <span className="s2-mono pe-val">{rate(videoMbps)}bit/s</span>
          </div>
          <div className="pe-slider">
            <input
              type="range"
              min={1}
              max={40}
              step={0.5}
              value={videoMbps}
              disabled={busy}
              onChange={(e) => set(nvencRates(Number(e.target.value)))}
            />
            <div className="pe-ticks s2-small s2-muted">
              <span>1</span>
              <span>monitoring 3–6</span>
              <span>web 8–12</span>
              <span>contribution 20+</span>
              <span>40</span>
            </div>
          </div>

          <div className="pe-cols">
            <div>
              <div className="pe-label">Keyframe interval</div>
              {seg(form.video_gop, GOPS.map((g) => ({ v: g.v, label: g.label })), (v) => set({ video_gop: v }))}
            </div>
            <label className="s2-field">
              <span className="pe-label" style={{ margin: 0 }}>
                Encoder speed
              </span>
              <select value={form.video_preset} disabled={busy} onChange={(e) => set({ video_preset: e.target.value })}>
                {speedOptions.map((s) => (
                  <option key={s.id} value={s.id}>
                    {s.label}
                  </option>
                ))}
              </select>
            </label>
          </div>

          <div className="pe-label">Audio channels</div>
          {seg(
            form.audio_channels <= 2 ? 2 : form.audio_channels <= 4 ? 4 : 8,
            AUDIO_CH.map((a) => ({ v: a.v, label: a.label, sub: a.sub })),
            (v) => set({ audio_channels: v }),
            "wide",
          )}
          <div className="pe-label">AAC bitrate per stereo pair</div>
          {seg(
            audioKbps,
            AUDIO_KBPS.map((k) => ({ v: k, label: `${k}k` })),
            (k) => set({ audio_bitrate: `${k}k` }),
          )}
        </>
      )}

      {summary}

      {error ? <div className="s2-err">{error}</div> : null}
      {notice && !error ? <div className="s2-small pe-notice">{notice}</div> : null}
      <div className="s2-row">
        <button type="button" className="s2-btn primary" disabled={busy} onClick={save}>
          {busy ? "Saving…" : editingId ? "Save changes" : "Create preset"}
        </button>
        {editingId ? (
          <button type="button" className="s2-btn" disabled={busy} onClick={() => editing && startEdit(editing)}>
            Revert
          </button>
        ) : null}
      </div>
    </div>
  );

  const panel = (
    <div className="pe">
      <div className="pe-list">
        <button type="button" className="s2-btn pe-new" disabled={busy} onClick={startNew}>
          + New preset
        </button>
        {groups.map((g) => (
          <div key={g.family} className="pe-group">
            <div className="pe-group-title">{FAMILY_TITLE[g.family]}</div>
            {g.items.map((p) => (
              <button
                key={p.id}
                type="button"
                className={`pe-card ${editingId === p.id ? "on" : ""}`}
                onClick={() => startEdit(p)}
              >
                <span className="pe-card-label">{p.label}</span>
                <span className="pe-card-spec">{specLine(p)}</span>
                <span className="pe-card-use">
                  {usageChips(p.used_by).map((c) => (
                    <span key={c.k} className={`pe-use ${c.k}`}>
                      {c.text}
                    </span>
                  ))}
                  {!inUse(p.used_by) ? <span className="pe-use idle">unused</span> : null}
                </span>
              </button>
            ))}
          </div>
        ))}
        {kind === "rec" ? (
          <p className="s2-small s2-muted pe-foot">
            H.264/HEVC presets can also be used as the recording encode; edit them under Proxy / SRT presets.
          </p>
        ) : null}
      </div>
      {formPanel}
    </div>
  );

  if (embedded) return panel;

  return (
    <div className="modal-backdrop" onClick={onClose} role="presentation">
      <div className="modal-panel presets-modal" onClick={(e) => e.stopPropagation()} role="dialog" aria-label="Presets">
        <div className="modal-header">
          <h2>{kind === "proxy" ? "Proxy presets" : "Recording presets"}</h2>
          <button type="button" className="modal-close" onClick={onClose} aria-label="Close">
            ×
          </button>
        </div>
        {panel}
      </div>
    </div>
  );
}
