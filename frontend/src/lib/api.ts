import { mediaBase } from "@/lib/mediaBase";

const API_KEY = process.env.NEXT_PUBLIC_API_KEY ?? "";

// Local: set NEXT_PUBLIC_* in .env.local and talk to backend directly.
// k3s: image is built with empty NEXT_PUBLIC_* so the browser uses same-origin;
// nginx proxies to the capture host and injects X-API-Key from Secret API_KEY.

export interface Stream {
  id: number;
  name: string;
  status: "running" | "waiting" | "stopped" | "error";
  error?: string;
  format?: string;
  /** Source luma bit depth when known (8 or 10). */
  bit_depth?: number | null;
  /** Resolved HQ mezz OP for live signal, e.g. `DNxHD 185`. */
  mezz_label?: string | null;
  /** True while HQ/mezz file REC is active. */
  hq_recording?: boolean;
  encode_preset: string;
  /** Mezz/REC encode preset (falls back to encode_preset when unset). */
  record_preset?: string;
  hls_url: string;
  /** Bumps when capture graph relaunches — remount HLS players. */
  preview_epoch?: number;
  /** Live encode chain running (ST 2110 channels start it on demand). */
  live_encode?: boolean;
  /** SRT's own encode preset (ST 2110); null = the encode preset. */
  srt_preset?: string | null;
  tsl_index?: number;
  tsl_text?: string;
}

export function isCaptureOn(status: Stream["status"]): boolean {
  return status === "running" || status === "waiting";
}

export interface EncodePreset {
  id: string;
  label: string;
  video_codec: string;
  video_bitrate: string;
  video_maxrate: string;
  video_bufsize: string;
  video_preset: string;
  video_gop: number;
  audio_bitrate: string;
  audio_channels: number;
  /** Channels using this preset, per role (from the list endpoint). */
  used_by?: PresetUsers;
}

export interface PresetUsers {
  proxy: number[];
  srt: number[];
  rec: number[];
  default: boolean;
}

function apiURL(path: string): string {
  return new URL(path, mediaBase()).toString();
}

async function apiFetch(path: string, init?: RequestInit): Promise<Response> {
  const headers = new Headers(init?.headers);
  if (!headers.has("Content-Type") && init?.body) {
    headers.set("Content-Type", "application/json");
  }
  if (API_KEY) {
    headers.set("X-API-Key", API_KEY);
  }
  return fetch(apiURL(path), { ...init, headers });
}

export async function fetchStreams(): Promise<Stream[]> {
  const res = await apiFetch("/api/streams");
  if (!res.ok) throw new Error(`fetchStreams: ${res.status}`);
  return res.json();
}

export async function fetchEncodePresets(): Promise<EncodePreset[]> {
  const res = await apiFetch("/api/encode/presets");
  if (!res.ok) throw new Error(`fetchEncodePresets: ${res.status}`);
  return res.json();
}

export async function setEncodePreset(id: number, preset: string): Promise<Stream> {
  const res = await apiFetch(`/api/streams/${id}/encode-preset`, {
    method: "PUT",
    body: JSON.stringify({ preset }),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `setEncodePreset: ${res.status}`);
  }
  return res.json();
}

export async function setRecordPreset(id: number, preset: string): Promise<Stream> {
  const res = await apiFetch(`/api/streams/${id}/record-preset`, {
    method: "PUT",
    body: JSON.stringify({ preset }),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `setRecordPreset: ${res.status}`);
  }
  return res.json();
}

export async function createEncodePreset(preset: EncodePreset): Promise<EncodePreset> {
  const res = await apiFetch("/api/encode/presets", {
    method: "POST",
    body: JSON.stringify(preset),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `createEncodePreset: ${res.status}`);
  }
  return res.json();
}

export async function updateEncodePreset(id: string, preset: Omit<EncodePreset, "id">): Promise<EncodePreset> {
  const res = await apiFetch(`/api/encode/presets/${encodeURIComponent(id)}`, {
    method: "PUT",
    body: JSON.stringify(preset),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `updateEncodePreset: ${res.status}`);
  }
  return res.json();
}

export async function deleteEncodePreset(id: string): Promise<void> {
  const res = await apiFetch(`/api/encode/presets/${encodeURIComponent(id)}`, { method: "DELETE" });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `deleteEncodePreset: ${res.status}`);
  }
}


export async function startStream(id: number): Promise<void> {
  const res = await apiFetch(`/api/streams/${id}/start`, { method: "POST" });
  if (!res.ok) throw new Error(`startStream: ${res.status}`);
}

export async function stopStream(id: number): Promise<void> {
  const res = await apiFetch(`/api/streams/${id}/stop`, { method: "POST" });
  if (!res.ok) throw new Error(`stopStream: ${res.status}`);
}

export async function fetchStreamLogs(id: number): Promise<string[]> {
  const res = await apiFetch(`/api/streams/${id}/logs`);
  if (!res.ok) throw new Error(`fetchStreamLogs: ${res.status}`);
  const body = await res.json();
  return (body.lines ?? []) as string[];
}

export interface RecordingSchedule {
  start_at: string;
  stop_at: string;
  phase?: "pending" | "waiting" | "active";
  /** When true, schedule starts/stops proxy recording. */
  arm_proxy?: boolean;
  /** When true, schedule starts/stops HQ recording. Defaults to true. */
  arm_hq?: boolean;
}

export interface RecordingRoleInfo {
  status: "idle" | "recording";
  started_at?: string;
  file_path?: string;
  elapsed_sec?: number;
  encoding?: boolean;
}

export interface RecordingInfo {
  id: number;
  status: "idle" | "recording";
  name: string;
  category: string;
  started_at?: string;
  file_path?: string;
  elapsed_sec?: number;
  bitrate_kbps?: number;
  encoding?: boolean;
  schedule?: RecordingSchedule;
  /** Independent proxy file (tee `e` / encode preset). */
  proxy?: RecordingRoleInfo;
  /** Independent HQ / mezz file (record preset). */
  hq?: RecordingRoleInfo;
}

export interface LibraryCategory {
  name: string;
  file_count: number;
}

export interface LibraryFile {
  category: string;
  name: string;
  size: number;
  mod_time: string;
  url: string;
}

export interface AudioLevels {
  l: number;
  r: number;
  channels?: number[];
}

export interface SystemMetrics {
  cpu_percent: number;
  mem_used_bytes: number;
  mem_total_bytes: number;
  mem_percent: number;
  disk_used_bytes: number;
  disk_total_bytes: number;
  disk_percent: number;
  disk_path?: string;
  gpu_available: boolean;
  nvenc_percent?: number;
  nvdec_percent?: number;
  gpu_percent?: number;
  gpu_mem_used_mb?: number;
  gpu_mem_total_mb?: number;
  gpu_name?: string;
  gpu_driver?: string;
  gpu_temp_c?: number;
  gpu_power_w?: number;
  gpu_power_limit_w?: number;
  gpu_encoder_sessions?: number;
  gpu_encoder_fps?: number;
  hostname?: string;
  cpu_cores?: number;
  load_avg?: [number, number, number];
  host_uptime_secs?: number;
  engine_uptime_secs?: number;
  net_rx_bps?: number;
  net_tx_bps?: number;
  net_ifaces?: string[];
  encode_kbps_total?: number;
  srt_kbps_total?: number;
  sampled_at_ms?: number;
  nvenc_used?: number;
  nvenc_limit?: number;
  inputs?: SystemInput[];
}

/** Per channel: DeckLink card view of the input vs the encode / TC pipeline. */
export interface SystemInput {
  id: number;
  name: string;
  device: string;
  card: { locked: boolean; detected_mode: string | null; current_mode: string | null } | null;
  encode: {
    status: string;
    locked_mode: string | null;
    bitrate_kbps?: number | null;
    srt: boolean;
    srt_kbps?: number | null;
    recording: boolean;
  };
  tc: { status: string; mode: string | null } | null;
}

/** One 2 s sample from the engine's history ring buffer. */
export interface SystemHistPoint {
  t: number;
  cpu: number;
  mem: number;
  gpu?: number;
  nvenc?: number;
  nvdec?: number;
  vram?: number;
  temp?: number;
  rx_mbps?: number;
  tx_mbps?: number;
  enc_mbps: number;
  srt_mbps: number;
}

export async function fetchSystemMetrics(): Promise<SystemMetrics> {
  const res = await apiFetch("/api/system");
  if (!res.ok) throw new Error(`fetchSystemMetrics: ${res.status}`);
  return res.json();
}

export async function fetchSystemHistory(): Promise<{ interval_ms: number; points: SystemHistPoint[] }> {
  const res = await apiFetch("/api/system/history");
  if (!res.ok) throw new Error(`fetchSystemHistory: ${res.status}`);
  return res.json();
}

/** Same shape as a history point, from a live `/api/system` sample. */
export function histPointFromMetrics(m: SystemMetrics): SystemHistPoint | null {
  if (m.sampled_at_ms == null) return null;
  const r1 = (v: number) => Math.round(v * 10) / 10;
  return {
    t: m.sampled_at_ms,
    cpu: r1(m.cpu_percent),
    mem: r1(m.mem_percent),
    gpu: m.gpu_percent,
    nvenc: m.nvenc_percent,
    nvdec: m.nvdec_percent,
    vram:
      m.gpu_mem_used_mb != null && m.gpu_mem_total_mb
        ? r1((m.gpu_mem_used_mb / m.gpu_mem_total_mb) * 100)
        : undefined,
    temp: m.gpu_temp_c,
    rx_mbps: m.net_rx_bps != null ? r1(m.net_rx_bps / 1e6) : undefined,
    tx_mbps: m.net_tx_bps != null ? r1(m.net_tx_bps / 1e6) : undefined,
    enc_mbps: r1((m.encode_kbps_total ?? 0) / 1000),
    srt_mbps: r1((m.srt_kbps_total ?? 0) / 1000),
  };
}

export async function setRecordingName(id: number, name: string): Promise<RecordingInfo> {
  const res = await apiFetch(`/api/recordings/${id}/name`, {
    method: "PUT",
    body: JSON.stringify({ name }),
  });
  if (!res.ok) throw new Error(`setRecordingName: ${res.status}`);
  return res.json();
}

export async function setRecordingCategory(id: number, category: string): Promise<RecordingInfo> {
  const res = await apiFetch(`/api/recordings/${id}/category`, {
    method: "PUT",
    body: JSON.stringify({ category }),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `setRecordingCategory: ${res.status}`);
  }
  return res.json();
}

export async function setRecordingSchedule(
  id: number,
  startAt: string,
  stopAt: string,
  arms?: { arm_proxy?: boolean; arm_hq?: boolean },
): Promise<RecordingInfo> {
  const res = await apiFetch(`/api/recordings/${id}/schedule`, {
    method: "PUT",
    body: JSON.stringify({
      start_at: startAt,
      stop_at: stopAt,
      arm_proxy: arms?.arm_proxy ?? false,
      arm_hq: arms?.arm_hq ?? true,
    }),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `setRecordingSchedule: ${res.status}`);
  }
  return res.json();
}

export async function clearRecordingSchedule(id: number): Promise<RecordingInfo> {
  const res = await apiFetch(`/api/recordings/${id}/schedule`, { method: "DELETE" });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `clearRecordingSchedule: ${res.status}`);
  }
  return res.json();
}

export async function startProxyRecording(id: number): Promise<RecordingInfo> {
  const res = await apiFetch(`/api/recordings/${id}/proxy/start`, { method: "POST" });
  if (!res.ok) throw new Error(`startProxyRecording: ${res.status}`);
  return res.json();
}

export async function stopProxyRecording(id: number): Promise<RecordingInfo> {
  const res = await apiFetch(`/api/recordings/${id}/proxy/stop`, { method: "POST" });
  if (!res.ok) throw new Error(`stopProxyRecording: ${res.status}`);
  return res.json();
}

export async function startHqRecording(id: number): Promise<RecordingInfo> {
  const res = await apiFetch(`/api/recordings/${id}/hq/start`, { method: "POST" });
  if (!res.ok) throw new Error(`startHqRecording: ${res.status}`);
  return res.json();
}

export async function stopHqRecording(id: number): Promise<RecordingInfo> {
  const res = await apiFetch(`/api/recordings/${id}/hq/stop`, { method: "POST" });
  if (!res.ok) throw new Error(`stopHqRecording: ${res.status}`);
  return res.json();
}

export async function fetchRecordingsPath(): Promise<string> {
  const res = await apiFetch("/api/settings/recordings-path");
  if (!res.ok) throw new Error(`fetchRecordingsPath: ${res.status}`);
  const body = await res.json();
  return body.path as string;
}

export async function setRecordingsPath(path: string): Promise<string> {
  const res = await apiFetch("/api/settings/recordings-path", {
    method: "PUT",
    body: JSON.stringify({ path }),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `setRecordingsPath: ${res.status}`);
  }
  const body = await res.json();
  return body.path as string;
}

export interface ChannelWorkflowConfig {
  mode: "pair" | "tc" | "remote_commentator";
}

export async function updateWorkflow(
  id: number,
  patch: Partial<ChannelWorkflowConfig>,
): Promise<{ id: number; mode: ChannelWorkflowConfig["mode"] }> {
  const res = await apiFetch(`/api/workflows/${id}`, {
    method: "PUT",
    body: JSON.stringify(patch),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `updateWorkflow: ${res.status}`);
  }
  return res.json();
}

export async function fetchLibraryCategories(): Promise<LibraryCategory[]> {
  const res = await apiFetch("/api/library/categories");
  if (!res.ok) throw new Error(`fetchLibraryCategories: ${res.status}`);
  return res.json();
}

export async function createLibraryCategory(name: string): Promise<LibraryCategory> {
  const res = await apiFetch("/api/library/categories", {
    method: "POST",
    body: JSON.stringify({ name }),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `createLibraryCategory: ${res.status}`);
  }
  return res.json();
}

export async function renameLibraryCategory(name: string, newName: string): Promise<LibraryCategory> {
  const res = await apiFetch(`/api/library/categories/${encodeURIComponent(name)}`, {
    method: "PUT",
    body: JSON.stringify({ name: newName }),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `renameLibraryCategory: ${res.status}`);
  }
  return res.json();
}

export async function deleteLibraryCategory(name: string): Promise<void> {
  const res = await apiFetch(`/api/library/categories/${encodeURIComponent(name)}`, { method: "DELETE" });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `deleteLibraryCategory: ${res.status}`);
  }
}

export async function fetchLibraryFiles(category?: string): Promise<LibraryFile[]> {
  const q = category ? `?category=${encodeURIComponent(category)}` : "";
  const res = await apiFetch(`/api/library/files${q}`);
  if (!res.ok) throw new Error(`fetchLibraryFiles: ${res.status}`);
  return res.json();
}

/** file_id for a recordings-library clip (matches backend EncodeLibraryRef). */
export function encodeLibraryPlayRef(category: string, name: string): string {
  return `lib:${encodeURIComponent(category)}/${encodeURIComponent(name)}`;
}

/** Direct media URL for <video>/<a download>. Supports Range; uses api_key query when needed locally. */
export function libraryFileURL(category: string, name: string, opts?: { download?: boolean }): string {
  const path = `/api/library/file/${encodeURIComponent(category)}/${encodeURIComponent(name)}`;
  const params = new URLSearchParams();
  if (API_KEY) params.set("api_key", API_KEY);
  if (opts?.download) params.set("download", "1");
  const q = params.toString();
  const url = apiURL(path);
  return q ? `${url}?${q}` : url;
}

export async function deleteLibraryFile(category: string, name: string): Promise<void> {
  const res = await apiFetch(
    `/api/library/file/${encodeURIComponent(category)}/${encodeURIComponent(name)}`,
    { method: "DELETE" },
  );
  if (!res.ok) throw new Error(`deleteLibraryFile: ${res.status}`);
}

export async function moveLibraryFile(
  fromCategory: string,
  toCategory: string,
  name: string,
): Promise<LibraryFile> {
  const res = await apiFetch("/api/library/move", {
    method: "POST",
    body: JSON.stringify({
      from_category: fromCategory,
      to_category: toCategory,
      name,
    }),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `moveLibraryFile: ${res.status}`);
  }
  return res.json();
}

export interface SrtInfo {
  id: number;
  status: "idle" | "streaming";
  mode: "listener" | "caller";
  port: number;
  target: string;
  has_passphrase: boolean;
  latency_ms: number;
  publish_url: string;
  error?: string;
  bitrate_kbps?: number;
  sending?: boolean;
}

export type SrtUpdateInput = {
  mode?: "listener" | "caller";
  port?: number;
  target?: string;
  passphrase?: string;
  latency_ms?: number;
};

export async function fetchSrt(id: number): Promise<SrtInfo> {
  const res = await apiFetch(`/api/srt/${id}`);
  if (!res.ok) throw new Error(`fetchSrt: ${res.status}`);
  return res.json();
}

export async function updateSrt(id: number, body: SrtUpdateInput): Promise<SrtInfo> {
  const res = await apiFetch(`/api/srt/${id}`, {
    method: "PUT",
    body: JSON.stringify(body),
  });
  if (!res.ok) {
    const errBody = await res.json().catch(() => ({}));
    throw new Error(errBody.error || `updateSrt: ${res.status}`);
  }
  return res.json();
}

export async function startSrt(id: number): Promise<SrtInfo> {
  const res = await apiFetch(`/api/srt/${id}/start`, { method: "POST" });
  if (!res.ok) {
    const errBody = await res.json().catch(() => ({}));
    throw new Error(errBody.error || `startSrt: ${res.status}`);
  }
  return res.json();
}

export async function stopSrt(id: number): Promise<SrtInfo> {
  const res = await apiFetch(`/api/srt/${id}/stop`, { method: "POST" });
  if (!res.ok) {
    const errBody = await res.json().catch(() => ({}));
    throw new Error(errBody.error || `stopSrt: ${res.status}`);
  }
  return res.json();
}

export interface PlayoutFormat {
  code: string;
  label: string;
  width: number;
  height: number;
  fps: number;
  interlaced: boolean;
}

export interface PlayoutDevice {
  name: string; // unique sink id for FFmpeg
  label?: string; // display name
  open_name?: string; // name that accepted format probe
  formats: PlayoutFormat[];
  probe_log?: string;
  busy?: boolean;
  busy_reason?: string;
}

export interface PlayoutClient {
  id: number;
  name: string;
	status: "stopped" | "waiting" | "running" | "paused" | "error";
  device: string;
  device_label?: string;
  format_code: string;
  decklink_out?: boolean;
  fixed?: boolean;
  source?: "srt" | "file";
  file_id?: string;
  file_name?: string;
  loop?: boolean;
  mark_in_sec?: number;
  mark_out_sec?: number | null;
  mode: "listener" | "caller";
  port: number;
  target: string;
  has_passphrase: boolean;
  latency_ms: number;
  bitrate_kbps?: number;
  duration_sec?: number;
  elapsed_sec?: number;
  remain_sec?: number;
  video_codec?: string;
  audio_codec?: string;
  audio_tracks?: number;
  audio_channels?: number;
  sending?: boolean;
  reconnects?: number;
  error?: string;
  listen_url?: string;
}

export type PlayoutUpdateInput = {
  name?: string;
  device?: string;
  device_label?: string;
  format_code?: string;
  decklink_out?: boolean;
  source?: "srt" | "file";
  file_id?: string;
  loop?: boolean;
  mark_in_sec?: number;
  mark_out_sec?: number | null;
  mode?: "listener" | "caller";
  port?: number;
  target?: string;
  passphrase?: string;
  latency_ms?: number;
};

export interface PlayoutMediaItem {
  id: string;
  name: string;
  size: number;
  created_at: string;
}

export function isPlayoutOn(status: PlayoutClient["status"]): boolean {
  return status === "running" || status === "waiting" || status === "paused";
}

export function isPlayoutPaused(status: PlayoutClient["status"]): boolean {
  return status === "paused";
}

export async function fetchPlayoutDevices(refresh = false): Promise<PlayoutDevice[]> {
  const q = refresh ? "?refresh=1" : "";
  const res = await apiFetch(`/api/playout/devices${q}`);
  if (!res.ok) throw new Error(`fetchPlayoutDevices: ${res.status}`);
  return res.json();
}

export async function fetchPlayoutClients(): Promise<PlayoutClient[]> {
  const res = await apiFetch("/api/playout");
  if (!res.ok) throw new Error(`fetchPlayoutClients: ${res.status}`);
  return res.json();
}

export async function updatePlayoutClient(id: number, body: PlayoutUpdateInput): Promise<PlayoutClient> {
  const res = await apiFetch(`/api/playout/${id}`, {
    method: "PUT",
    body: JSON.stringify(body),
  });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `updatePlayoutClient: ${res.status}`);
  }
  return res.json();
}

export type TcLoopPosition = "bottom_right" | "bottom_left" | "top_right" | "top_left" | "center";
export type TcLoopSource = "tod" | "external";

export interface TcLoopInfo {
  id: number;
  enabled: boolean;
  status: "off" | "running" | "restarting" | "error";
  source: TcLoopSource;
  udp_port: number;
  fontsize: number;
  opacity: number;
  position: TcLoopPosition;
  /** Normalized overlay anchor 0..=1 (top-left of text). */
  x?: number;
  y?: number;
  error?: string;
  timecode?: string;
  /** Live signal format, e.g. `1080i50`. */
  format?: string;
  /** Locked DeckLink mode (IN=OUT). */
  mode?: string;
}

export type TcLoopUpdateInput = {
  enabled?: boolean;
  source?: TcLoopSource;
  udp_port?: number;
  fontsize?: number;
  opacity?: number;
  position?: TcLoopPosition;
  x?: number;
  y?: number;
};

export async function fetchTcLoop(id: number): Promise<TcLoopInfo> {
  const res = await apiFetch(`/api/playout/${id}/tc-loop`);
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `fetchTcLoop: ${res.status}`);
  }
  return res.json();
}

export async function updateTcLoop(id: number, body: TcLoopUpdateInput): Promise<TcLoopInfo> {
  const res = await apiFetch(`/api/playout/${id}/tc-loop`, {
    method: "PUT",
    body: JSON.stringify(body),
  });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `updateTcLoop: ${res.status}`);
  }
  return res.json();
}

export async function startPlayout(id: number): Promise<PlayoutClient> {
  const res = await apiFetch(`/api/playout/${id}/start`, { method: "POST" });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `startPlayout: ${res.status}`);
  }
  return res.json();
}

export async function stopPlayout(id: number): Promise<PlayoutClient> {
  const res = await apiFetch(`/api/playout/${id}/stop`, { method: "POST" });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `stopPlayout: ${res.status}`);
  }
  return res.json();
}

export async function pausePlayout(id: number): Promise<PlayoutClient> {
  const res = await apiFetch(`/api/playout/${id}/pause`, { method: "POST" });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `pausePlayout: ${res.status}`);
  }
  return res.json();
}

export async function resumePlayout(id: number): Promise<PlayoutClient> {
  const res = await apiFetch(`/api/playout/${id}/resume`, { method: "POST" });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `resumePlayout: ${res.status}`);
  }
  return res.json();
}

export async function fetchPlayoutLogs(id: number): Promise<string[]> {
  const res = await apiFetch(`/api/playout/${id}/logs`);
  if (!res.ok) throw new Error(`fetchPlayoutLogs: ${res.status}`);
  const body = await res.json();
  return (body.lines ?? []) as string[];
}

export async function fetchPlayoutMedia(): Promise<PlayoutMediaItem[]> {
  const res = await apiFetch("/api/playout/media");
  if (!res.ok) throw new Error(`fetchPlayoutMedia: ${res.status}`);
  return res.json();
}

export async function uploadPlayoutMedia(file: File): Promise<PlayoutMediaItem> {
  const form = new FormData();
  form.append("file", file);
  const headers = new Headers();
  if (API_KEY) headers.set("X-API-Key", API_KEY);
  const res = await fetch(apiURL("/api/playout/media"), {
    method: "POST",
    headers,
    body: form,
  });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    if (res.status === 413) {
      throw new Error("File too large for proxy (nginx body limit). Redeploy frontend with 16g limit.");
    }
    if (res.status === 401) {
      throw new Error("Unauthorized — check API key / nginx inject");
    }
    if (res.status === 404) {
      throw new Error("Upload endpoint missing — rebuild/restart backend on capture host");
    }
    throw new Error(err.error || `uploadPlayoutMedia: ${res.status}`);
  }
  return res.json();
}

export async function deletePlayoutMedia(id: string): Promise<void> {
  const res = await apiFetch(`/api/playout/media/${encodeURIComponent(id)}`, { method: "DELETE" });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `deletePlayoutMedia: ${res.status}`);
  }
}

export interface CommentatorIntercomSlot {
  id: number;
  name: string;
  enabled: boolean;
}

export interface CommentatorInfo {
  id: number;
  enabled: boolean;
  status: "off" | "waiting" | "session_active" | "connected";
  session_active: boolean;
  connected: boolean;
  ptt_channel: number;
  invite_url?: string;
  session_expires_at?: string;
  session_pin?: string;
  intercom: CommentatorIntercomSlot[];
  output_format?: string;
  output_device?: string;
  display_name?: string;
  error?: string;
}

export interface CommentatorQualitySettings {
  to_commentator_video: string;
  to_commentator_audio: string;
  from_commentator_video: string;
  from_commentator_audio: string;
}

export interface CommentatorSettings {
  intercom: CommentatorIntercomSlot[];
  output_format?: string;
  display_name?: string;
  quality?: CommentatorQualitySettings;
}

export interface CommentatorSessionInfo {
  token: string;
  invite_url: string;
  pin: string;
  expires_at: string;
}

export async function fetchCommentator(id: number): Promise<CommentatorInfo> {
  const res = await apiFetch(`/api/commentator/${id}`);
  if (!res.ok) throw new Error(`fetchCommentator: ${res.status}`);
  return res.json();
}

export async function fetchCommentatorSettings(id: number): Promise<CommentatorSettings> {
  const res = await apiFetch(`/api/commentator/${id}/settings`);
  if (!res.ok) throw new Error(`fetchCommentatorSettings: ${res.status}`);
  return res.json();
}

export async function updateCommentatorSettings(
  id: number,
  body: {
    intercom?: CommentatorIntercomSlot[];
    output_format?: string;
    display_name?: string;
    quality?: CommentatorQualitySettings;
  },
): Promise<CommentatorSettings> {
  const res = await apiFetch(`/api/commentator/${id}/settings`, {
    method: "PUT",
    body: JSON.stringify(body),
  });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `updateCommentatorSettings: ${res.status}`);
  }
  return res.json();
}

export async function createCommentatorSession(id: number): Promise<CommentatorSessionInfo> {
  const res = await apiFetch(`/api/commentator/${id}/session`, { method: "POST" });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `createCommentatorSession: ${res.status}`);
  }
  return res.json();
}

export async function revokeCommentatorSession(id: number): Promise<CommentatorInfo> {
  const res = await apiFetch(`/api/commentator/${id}/session`, { method: "DELETE" });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `revokeCommentatorSession: ${res.status}`);
  }
  return res.json();
}

export type DashboardSnapshot = {
  type: "snapshot";
  streams: Stream[];
  playout: PlayoutClient[];
  tc: TcLoopInfo[];
  commentator?: CommentatorInfo[];
  recordings: RecordingInfo[];
  srt: SrtInfo[];
  workflows?: Record<string, Partial<ChannelWorkflowConfig>>;
  meters_encode: Record<string, AudioLevels>;
  meters_playout: Record<string, AudioLevels>;
};


// ---- ST 2110 receive path (/api/st2110; 404 when the engine has none) ----

export interface St2110Leg {
  packets: number;
  bytes: number;
  /** Packets this leg delivered first (used). */
  used: number;
  /** Packets missing on this leg alone. */
  lost: number;
  /** Of those, filled in from the other leg (ST 2022-7). Video only. */
  recovered?: number;
  ssrc: number | null;
}

export interface St2110Stats {
  ok?: boolean;
  last_problem_s_ago?: number | null;
  uptime_s?: number;
  latency_ms?: { min: number; avg: number; max: number } | null;
  legs: St2110Leg[];
  packets_used: number;
  packets_dup: number;
  packets_late: number;
  packets_bad: number;
  resets: number;
  // video
  frames?: number;
  frames_incomplete?: number;
  frames_missing?: number;
  missing_bytes?: number;
  packets_expected?: number;
  packets_unrecovered?: number;
  frame_rate_nominal?: number;
  // audio
  chunks?: number;
  frames_lost?: number;
}

export interface St2110LegSpec {
  group: string;
  source: string | null;
  port: number;
  interface_ip: string;
}

export interface St2110Stream {
  device: number;
  kind: "video" | "audio";
  receiver_id: string;
  format: string;
  legs: (St2110LegSpec | null)[];
  channel_device: string;
  snapshot: string | null;
  status: { running: boolean; error: string | null; units_per_sec: number; stats: St2110Stats | null };
}

export interface St2110Status {
  rx: {
    ready: boolean;
    error: string | null;
    ports: St2110Port[];
    /** Busy-polling receive cores; busy_pct near 100 = saturated. */
    workers?: { cpu: number; streams: number; busy_pct: number }[];
    tx?: {
      cpus: number[];
      /** Transmit threads, one per core; busy_pct near 100 = saturated. */
      threads?: { cpu: number; streams: number; busy_pct: number }[];
      hardware_pacing: boolean;
      streams: number;
      ports: { pci: string; opackets: number; oerrors: number; scheduler: Record<string, number> }[];
      error: string | null;
    } | null;
  } | null;
  init_error: string | null;
  streams: St2110Stream[];
  failed: { device: number; kind: string; receiver_id: string; error: string }[];
  /** Kernel network interfaces of the host. */
  host_interfaces?: HostInterface[];
}

/** One DPDK port (ST 2110 leg), counters since start. */
export interface St2110Port {
  pci: string;
  ipackets: number;
  imissed: number;
  ierrors: number;
  rx_nombuf: number;
  ibytes?: number;
  opackets?: number;
  obytes?: number;
  oerrors?: number;
  link_up?: boolean;
  speed_mbps?: number;
  mac?: string;
}

export interface HostInterface {
  name: string;
  pci: string | null;
  mac: string;
  operstate: string;
  speed_mbps: number | null;
  mtu: number;
  addresses: string[];
  rx_bytes: number;
  tx_bytes: number;
  rx_packets: number;
  tx_packets: number;
  rx_dropped: number;
  rx_errors: number;
  tx_errors: number;
}

/** ST 2110 receive status, or `null` if this engine has no ST 2110 input. */
export async function fetchSt2110(): Promise<St2110Status | null> {
  const res = await apiFetch("/api/st2110");
  if (res.status === 404) return null;
  if (!res.ok) throw new Error(`st2110: ${res.status}`);
  return res.json();
}

// ---- ST 2110 outputs (senders), playback ----

export interface St2110SendStatus {
  running: boolean;
  error: string | null;
  packets: number;
  frames: number;
  repeated: number;
  source_frames: number;
  source_dropped: number;
  skipped: number;
  tx_dropped: number;
  mbps: number;
  legs: number;
}

export interface St2110Sender {
  device: number;
  kind: "video" | "audio";
  sender_id: string;
  source: string;
  timecode: string | null;
  snapshot: string | null;
  status: St2110SendStatus;
}

export interface St2110StatusWithSenders extends St2110Status {
  senders?: St2110Sender[];
  senders_failed?: { device: number; kind: string; sender_id: string; error: string }[];
}

export interface PlaybackItem {
  id: string;
  name: string;
}

export interface PlaybackStatus {
  state: "stopped" | "playing" | "paused" | "error";
  items: PlaybackItem[];
  index: number | null;
  looping: boolean;
  position_s: number | null;
  duration_s: number | null;
  error: string | null;
  format: string;
}

export interface St2110Output {
  device: number;
  label: string;
  /** In use: `test`, `multiview`, `playback`, `channel:N`, `tc:N`. */
  source: string;
  configured_source: string;
  /** Current video mode, e.g. `1080i50`. */
  video_format: string;
  /** Format chosen in the UI (fixed-format sources). */
  format_override: string | null;
  audio_channels: number;
  /** Enabled by the controller (IS-05 master_enable). */
  enabled: boolean;
  video_legs: (string | null)[];
  playback: PlaybackStatus | null;
  /** Video delay (input sources), ms; audio follows. */
  delay_ms: number;
  /** What the delay is doing (input sources only). */
  delay: OutputDelayStatus | null;
}

export interface OutputDelayStatus {
  delay_ms: number;
  /** How far back the buffer reaches, ms. */
  buffered_ms: number;
  /** Still filling: the output holds its last picture. */
  filling: boolean;
  dropped: number;
}

export interface St2110ChannelInput {
  id: number;
  name: string;
  device?: string;
  /** ST 2110 input number (receiver device), when the channel is on one. */
  input: number | null;
}

export interface St2110Outputs {
  outputs: St2110Output[];
  channels: St2110ChannelInput[];
  /** ST 2110 inputs (video receivers) a channel can use. */
  inputs?: number[];
}

export async function addSt2110Channel(name: string, input: number): Promise<{ id: number }> {
  const res = await apiFetch("/api/st2110/channels", { method: "POST", body: JSON.stringify({ name, input }) });
  return jsonOrThrow(res, "add channel");
}

export async function updateSt2110Channel(id: number, body: { name?: string; input?: number }): Promise<void> {
  const res = await apiFetch(`/api/st2110/channels/${id}`, { method: "PUT", body: JSON.stringify(body) });
  await jsonOrThrow(res, "update channel");
}

export async function setSt2110SrtPreset(id: number, preset: string | null): Promise<Stream> {
  const res = await apiFetch(`/api/st2110/channels/${id}/srt-preset`, { method: "PUT", body: JSON.stringify({ preset }) });
  return jsonOrThrow(res, "SRT preset");
}

export async function removeSt2110Channel(id: number): Promise<void> {
  const res = await apiFetch(`/api/st2110/channels/${id}`, { method: "DELETE" });
  await jsonOrThrow(res, "remove channel");
}

async function jsonOrThrow<T>(res: Response, what: string): Promise<T> {
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    throw new Error(err.error || `${what}: ${res.status}`);
  }
  return res.json();
}

export async function fetchSt2110Full(): Promise<St2110StatusWithSenders | null> {
  const res = await apiFetch("/api/st2110");
  if (res.status === 404) return null;
  return jsonOrThrow(res, "st2110");
}

export async function fetchSt2110Outputs(): Promise<St2110Outputs> {
  return jsonOrThrow(await apiFetch("/api/st2110/outputs"), "st2110 outputs");
}

/** Delay an input-sourced output by `ms` (0–10000); audio follows. */
export async function setSt2110OutputDelay(device: number, ms: number): Promise<{ device: number; delay_ms: number }> {
  const res = await apiFetch(`/api/st2110/outputs/${device}/delay`, {
    method: "PUT",
    body: JSON.stringify({ delay_ms: Math.round(ms) }),
  });
  return jsonOrThrow(res, "set output delay");
}

export async function setSt2110OutputSource(device: number, source: string | null): Promise<St2110Outputs> {
  const res = await apiFetch(`/api/st2110/outputs/${device}/source`, {
    method: "PUT",
    body: JSON.stringify({ source }),
  });
  return jsonOrThrow(res, "set output source");
}

/** One leg (red, blue) of a receiver, as IS-05 has it. */
export interface St2110RxLeg {
  multicast_ip: string | null;
  source_ip: string | null;
  interface_ip: string | number | null;
  destination_port: string | number | null;
  rtp_enabled: boolean;
}

export interface St2110InputReceiver {
  receiver_id: string;
  format: "video" | "audio" | "data";
  master_enable: boolean;
  sender_id: string | null;
  /** The transport file (SDP) the controller gave it. */
  sdp: string | null;
  legs: St2110RxLeg[];
}

export interface St2110InputDetail {
  device: number;
  receivers: St2110InputReceiver[];
}

/** One leg of a sender; values are concrete when active, may be `auto` when staged. */
export interface St2110TxLeg {
  source_ip: string | null;
  destination_ip: string | null;
  source_port: string | number | null;
  destination_port: string | number | null;
  rtp_enabled: boolean;
}

export interface St2110OutputSender {
  sender_id: string;
  format: "video" | "audio" | "data";
  label: string;
  master_enable: boolean;
  receiver_id: string | null;
  legs: St2110TxLeg[];
  staged_legs: St2110TxLeg[];
  sdp: string;
}

export interface St2110OutputTransport {
  device: number;
  senders: St2110OutputSender[];
}

export interface St2110TransportEdit {
  format: "video" | "audio";
  master_enable?: boolean;
  legs?: { destination_ip?: string; destination_port?: number; rtp_enabled?: boolean }[];
}

/** The graph view's shared layout, kept by the engine. */
export interface GraphLayout {
  /** Node id → top-left position. */
  positions?: Record<string, { x: number; y: number }>;
  /** Processing nodes placed but not yet wired to an output. */
  /** Placed but not on air yet: a timecode inserter's input, a multiviewer's source string. */
  pending?: { id: string; kind: "tc" | "multiview"; input?: number; source?: string }[];
}

export async function fetchGraphLayout(): Promise<GraphLayout> {
  return jsonOrThrow(await apiFetch("/api/st2110/graph/layout"), "graph layout");
}

export async function saveGraphLayout(layout: GraphLayout): Promise<GraphLayout> {
  return jsonOrThrow(await apiFetch("/api/st2110/graph/layout", { method: "PUT", body: JSON.stringify(layout) }), "save graph layout");
}

/** A module (MXL source, …): publishes stream `module:ID` that outputs can play. */
export interface ModuleInfo {
  id: string;
  kind: string;
  config: Record<string, unknown>;
  stream: string;
  video_format: string | null;
  status: {
    state?: string;
    last_error?: string | null;
    errors?: number;
    video_flow?: string | null;
    audio_flow?: string | null;
    video_label?: string | null;
    audio_label?: string | null;
    video_format?: string | null;
    audio_channels?: number | null;
    grains?: number;
    grains_missed?: number;
    video_resyncs?: number;
    audio_chunks?: number;
    audio_missed?: number;
    audio_resyncs?: number;
    /** test-signal */
    frames?: number;
    pattern?: string;
    overlays?: Record<string, unknown>[];
    tone?: string | null;
    /** player (a PlaybackStatus; `state` is the module's, `playback` the player's) */
    playback?: PlaybackStatus["state"];
    current?: string | null;
    items?: PlaybackItem[];
    index?: number | null;
    looping?: boolean;
    position_s?: number | null;
    duration_s?: number | null;
    error?: string | null;
    format?: string;
    /** mxl-publish */
    domain?: string | null;
    grains_repeated_index?: number;
    samples?: number;
    dropped_video?: number;
    dropped_audio?: number;
    untimed?: number;
    /** converter */
    source?: string;
    input_format?: string | null;
    plan?: string | null;
    frames_in?: number;
    convert_ms?: number;
    audio_delay_ms?: number;
    /** mxl-send */
    stream?: string;
    receiver?: string;
    video?: MxlSendLane;
    audio?: MxlSendLane;
  };
}

/** One medium of an `mxl-send` module. */
export interface MxlSendLane {
  state: string;
  flow: string | null;
  links: number;
  last_error: string | null;
  transfers: number;
  samples: number;
  skips: number;
  stalls: number;
  /** Unix ms of the last transfer. */
  last_ms: number;
}

export interface ModuleKind {
  kind: string;
  label: string;
  description: string;
}

export interface Modules {
  kinds: ModuleKind[];
  modules: ModuleInfo[];
}

/** A flow in the MXL domain (the flow browser). */
export interface MxlFlowInfo {
  id: string;
  label: string | null;
  description: string | null;
  kind: "video" | "audio" | "data" | "other";
  media_type: string | null;
  /** NMOS group hint without its role (`…:Video`), pairing video and audio. */
  group: string | null;
  video_format: string | null;
  channels: number | null;
  sample_rate: number | null;
  /** Written in the last 2 s. */
  active: boolean;
  head_index: number | null;
  /** Written by this engine. */
  ours: boolean;
  /** Modules reading it. */
  modules: string[];
}

export async function fetchModules(): Promise<Modules> {
  return jsonOrThrow(await apiFetch("/api/st2110/modules"), "modules");
}

export async function addModule(kind: string, config: Record<string, unknown>): Promise<{ id: string }> {
  const res = await apiFetch("/api/st2110/modules", { method: "POST", body: JSON.stringify({ kind, config }) });
  return jsonOrThrow(res, "add module");
}

export async function updateModule(id: string, config: Record<string, unknown>): Promise<void> {
  const res = await apiFetch(`/api/st2110/modules/${encodeURIComponent(id)}`, { method: "PUT", body: JSON.stringify({ config }) });
  await jsonOrThrow(res, "update module");
}

/** A playback command to player module `id`. */
export async function sendModulePlayerCmd(id: string, body: PlaybackCmd): Promise<{ id: string; status: PlaybackStatus | null }> {
  const res = await apiFetch(`/api/st2110/modules/${encodeURIComponent(id)}/player`, { method: "POST", body: JSON.stringify(body) });
  return jsonOrThrow(res, "player");
}

export async function removeModule(id: string): Promise<void> {
  const res = await apiFetch(`/api/st2110/modules/${encodeURIComponent(id)}`, { method: "DELETE" });
  await jsonOrThrow(res, "remove module");
}

export async function fetchMxlFlows(): Promise<{ domain: string; flows: MxlFlowInfo[] }> {
  return jsonOrThrow(await apiFetch("/api/st2110/mxl/flows"), "MXL flows");
}

export async function fetchSt2110Input(device: number): Promise<St2110InputDetail> {
  return jsonOrThrow(await apiFetch(`/api/st2110/inputs/${device}`), "input");
}

export async function fetchSt2110OutputTransport(device: number): Promise<St2110OutputTransport> {
  return jsonOrThrow(await apiFetch(`/api/st2110/outputs/${device}/transport`), "output transport");
}

/** Set an output's destinations through IS-05 (activates immediately). */
export async function setSt2110OutputTransport(device: number, edit: St2110TransportEdit): Promise<St2110OutputTransport> {
  const res = await apiFetch(`/api/st2110/outputs/${device}/transport`, { method: "PATCH", body: JSON.stringify(edit) });
  return jsonOrThrow(res, "set output transport");
}

export async function setSt2110OutputFormat(device: number, format: string | null): Promise<void> {
  const res = await apiFetch(`/api/st2110/senders/${device}/format`, {
    method: "PUT",
    body: JSON.stringify({ format }),
  });
  await jsonOrThrow(res, "set output format");
}

export type PlaybackCmd =
  | { cmd: "play"; media: string[]; index?: number; loop?: boolean }
  | { cmd: "pause" | "resume" | "stop" | "next" }
  | { cmd: "jump"; index: number };

export async function sendPlaybackCmd(
  sender: number,
  body: PlaybackCmd,
): Promise<{ sender: number; status: PlaybackStatus | null }> {
  const res = await apiFetch(`/api/st2110/playback/${sender}`, {
    method: "POST",
    body: JSON.stringify(body),
  });
  return jsonOrThrow(res, "playback");
}

/* ---- Ganged (ISO) recording ------------------------------------------------ */

export interface GangResult {
  id: number;
  ok: boolean;
  error?: string;
}

/** Start HQ recordings on several channels on the same frame (same start timecode). */
export async function gangStart(ids: number[], proxy: boolean): Promise<{ start_at_tai_ns: string; results: GangResult[] }> {
  const res = await apiFetch("/api/recordings/gang/start", { method: "POST", body: JSON.stringify({ ids, proxy }) });
  return jsonOrThrow(res, "ganged start");
}

/** Stop several HQ recordings on the same frame; resolves when every file is closed. */
export async function gangStop(ids: number[], proxy: boolean): Promise<{ stop_at_tai_ns: string; results: GangResult[] }> {
  const res = await apiFetch("/api/recordings/gang/stop", { method: "POST", body: JSON.stringify({ ids, proxy }) });
  return jsonOrThrow(res, "ganged stop");
}

/** The current ISO group (server-side, shared by every browser). */
export interface GangInfo {
  ids: number[];
  proxy: boolean;
  /** Channels of the group still recording HQ. */
  recording: number[];
  start_at_tai_ns: string;
  started_at: string;
}

export async function fetchGang(): Promise<GangInfo | null> {
  const res = await apiFetch("/api/recordings/gang");
  const body = await jsonOrThrow<{ gang: GangInfo | null }>(res, "ISO group");
  return body.gang;
}

/** A live ST 2110 mezz (DNxHD / ProRes) recording. */
export interface MezzRecorderStatus {
  device: string;
  state: string;
  label: string;
  path: string;
  start_tc?: string | null;
  start_tai_ns?: number | null;
  frames: number;
  repeated: number;
  late: number;
  overload: number;
  audio_filled: number;
  audio_late: number;
  unaligned: number;
  error?: string | null;
}

export async function fetchMezzRecorders(): Promise<MezzRecorderStatus[]> {
  const res = await apiFetch("/api/st2110/recorders");
  return jsonOrThrow(res, "recorder status");
}
