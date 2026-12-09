"use client";

import { useCallback, useEffect, useState } from "react";
import EncodePresetsEditor from "@/components/EncodePresetsEditor";
import { useDashboard } from "@/hooks/useDashboard";
import {
  fetchEncodePresets,
  fetchRecordingsPath,
  setEncodePreset,
  setRecordingsPath,
  setRecordPreset,
  setSt2110SrtPreset,
  type EncodePreset,
} from "@/lib/api";
import { formatPresetLabel } from "@/lib/presetRoles";
import { useSt2110 } from "./useSt2110";

const isMezz = (codec: string) => /dnx|prores|avc-?intra|xavc/i.test(codec);

type Section = "channels" | "proxy" | "rec" | "storage";
const SECTIONS: { id: Section; label: string }[] = [
  { id: "channels", label: "Channel encodes" },
  { id: "proxy", label: "Proxy / SRT presets" },
  { id: "rec", label: "Recording presets" },
  { id: "storage", label: "Storage" },
];

/** Presets and what each channel encodes with. */
export default function SettingsView() {
  const [section, setSection] = useState<Section>("channels");
  const [presets, setPresets] = useState<EncodePreset[]>([]);
  const reload = useCallback(() => {
    fetchEncodePresets().then(setPresets).catch(() => {});
  }, []);
  useEffect(reload, [reload]);

  return (
    <div className="s2-settings">
      <nav className="s2-side" aria-label="Settings">
        {SECTIONS.map((s) => (
          <button key={s.id} type="button" className={section === s.id ? "active" : ""} onClick={() => setSection(s.id)}>
            {s.label}
          </button>
        ))}
      </nav>
      <div className="s2-settings-body">
        {section === "channels" ? <ChannelEncodes presets={presets} /> : null}
        {section === "proxy" ? <EncodePresetsEditor open embedded kind="proxy" onChanged={reload} /> : null}
        {section === "rec" ? <EncodePresetsEditor open embedded kind="rec" onChanged={reload} /> : null}
        {section === "storage" ? <Storage /> : null}
      </div>
    </div>
  );
}

type Field = "proxy" | "rec" | "srt";

const FAMILY_ORDER: [RegExp, string][] = [
  [/dnx/i, "DNxHD · MXF"],
  [/prores/i, "ProRes · MOV"],
  [/265|hevc/i, "HEVC · MP4"],
  [/./, "H.264 · MP4"],
];

/** `<option>`s grouped by codec family. */
function presetOptions(list: EncodePreset[]) {
  const groups = FAMILY_ORDER.map(([re, title]) => ({ title, items: [] as EncodePreset[], re }));
  for (const p of list) groups.find((g) => g.re.test(p.video_codec))?.items.push(p);
  return groups
    .filter((g) => g.items.length > 0)
    .map((g) => (
      <optgroup key={g.title} label={g.title}>
        {g.items
          .sort((a, b) => a.label.localeCompare(b.label))
          .map((p) => (
            <option key={p.id} value={p.id}>
              {formatPresetLabel(p)}
            </option>
          ))}
      </optgroup>
    ));
}

function ChannelEncodes({ presets }: { presets: EncodePreset[] }) {
  const { outputs } = useSt2110();
  const { streams, recordings } = useDashboard();
  const [busy, setBusy] = useState<string | null>(null);
  const [errors, setErrors] = useState<Record<string, string>>({});
  const channels = outputs?.channels ?? [];
  const live = presets.filter((p) => !isMezz(p.video_codec));
  const label = (id?: string | null) => presets.find((p) => p.id === id)?.label ?? id ?? "—";

  const apply = async (field: Field, ids: number[], value: string) => {
    setBusy(field);
    const errs: Record<string, string> = {};
    for (const id of ids) {
      try {
        if (field === "proxy") await setEncodePreset(id, value);
        else if (field === "rec") await setRecordPreset(id, value);
        else await setSt2110SrtPreset(id, value || null);
      } catch (e) {
        errs[`${field}-${id}`] = e instanceof Error ? e.message : String(e);
      }
    }
    setErrors((cur) => {
      const n = { ...cur };
      for (const id of ids) delete n[`${field}-${id}`];
      return { ...n, ...errs };
    });
    setBusy(null);
  };

  const all = channels.map((c) => c.id);
  const bulkSelect = (field: Field, options: EncodePreset[], allowDefault: boolean) => (
    <select
      value=""
      disabled={busy != null}
      onChange={(e) => {
        const v = e.target.value;
        if (v === "") return;
        const value = v === "__default" ? "" : v;
        if (window.confirm(`Set ${field === "rec" ? "recording" : field.toUpperCase()} encode on all ${all.length} channels?`))
          apply(field, all, value);
      }}
    >
      <option value="">Set all…</option>
      {allowDefault ? <option value="__default">Same as proxy</option> : null}
      {presetOptions(options)}
    </select>
  );

  return (
    <section>
      <h3 className="s2-h2">Channel encodes</h3>
      <p className="s2-muted s2-small">
        Proxy is the H.264/HEVC encode for proxy REC; SRT can use its own. Recording is the HQ file (DNxHD/ProRes record the
        original picture, interlace kept). Proxy and SRT changes restart the channel’s encoder and are refused while it records.
      </p>
      <table className="s2-table">
        <thead>
          <tr>
            <th>Channel</th>
            <th>Proxy</th>
            <th>SRT</th>
            <th>Recording (HQ)</th>
          </tr>
          <tr className="s2-bulkrow">
            <td className="s2-muted">All channels</td>
            <td>{bulkSelect("proxy", live, false)}</td>
            <td>{bulkSelect("srt", live, true)}</td>
            <td>{bulkSelect("rec", presets, false)}</td>
          </tr>
        </thead>
        <tbody>
          {channels.map((c) => {
            const s = streams.find((x) => x.id === c.id);
            const recOn = recordings[c.id]?.hq?.status === "recording" || recordings[c.id]?.proxy?.status === "recording";
            const err = (f: Field) => errors[`${f}-${c.id}`];
            return (
              <tr key={c.id}>
                <td>
                  <span className="s2-tile-num">{c.id}</span> {recordings[c.id]?.name || c.name}
                  {recOn ? <span className="s2-rec-inline">REC</span> : null}
                </td>
                <td>
                  <select value={s?.encode_preset ?? ""} disabled={busy != null || recOn} onChange={(e) => apply("proxy", [c.id], e.target.value)}>
                    {presetOptions(live)}
                  </select>
                  {err("proxy") ? <div className="s2-err">{err("proxy")}</div> : null}
                </td>
                <td>
                  <select value={s?.srt_preset ?? ""} disabled={busy != null || recOn} onChange={(e) => apply("srt", [c.id], e.target.value)}>
                    <option value="">Same as proxy ({label(s?.encode_preset)})</option>
                    {presetOptions(live)}
                  </select>
                  {err("srt") ? <div className="s2-err">{err("srt")}</div> : null}
                </td>
                <td>
                  <select
                    value={s?.record_preset || s?.encode_preset || ""}
                    disabled={busy != null || recordings[c.id]?.hq?.status === "recording"}
                    onChange={(e) => apply("rec", [c.id], e.target.value)}
                  >
                    {presetOptions(presets)}
                  </select>
                  {err("rec") ? <div className="s2-err">{err("rec")}</div> : null}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </section>
  );
}

function Storage() {
  const [path, setPath] = useState("");
  const [draft, setDraft] = useState("");
  const [msg, setMsg] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    fetchRecordingsPath()
      .then((p) => {
        setPath(p);
        setDraft(p);
      })
      .catch((e) => setMsg(String(e)));
  }, []);
  const save = async () => {
    setBusy(true);
    setMsg(null);
    try {
      const p = await setRecordingsPath(draft.trim());
      setPath(p);
      setDraft(p);
      setMsg("Saved.");
    } catch (e) {
      setMsg(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <section>
      <h3 className="s2-h2">Storage</h3>
      <label className="s2-field" style={{ maxWidth: 640 }}>
        <span>Recordings folder</span>
        <input value={draft} onChange={(e) => setDraft(e.target.value)} />
      </label>
      <div className="s2-row">
        <button type="button" className="s2-btn primary" disabled={busy || !draft.trim() || draft.trim() === path} onClick={save}>
          Save
        </button>
        {msg ? <span className="s2-small">{msg}</span> : null}
      </div>
    </section>
  );
}
