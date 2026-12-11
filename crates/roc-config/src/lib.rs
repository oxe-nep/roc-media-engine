//! Configuration for roc-media-engine (channels, encode presets, paths).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_recordings_dir")]
    pub recordings_dir: PathBuf,
    #[serde(default = "default_preview_dir")]
    pub preview_dir: PathBuf,
    /// Directory served as `/hls/{channel_id}/…` (GST writes preview here).
    #[serde(default = "default_hls_dir")]
    pub hls_dir: PathBuf,
    /// Public host for SRT listener publish URLs shown in the UI.
    #[serde(default = "default_public_host")]
    pub public_host: String,
    /// Max concurrent NVENC encode sessions (resource limit).
    #[serde(default = "default_max_nvenc")]
    pub max_nvenc_sessions: usize,
    /// NVIDIA GPUs to spread channel encodes over. Unset = all detected.
    #[serde(default)]
    pub gpus: Option<u32>,
    #[serde(default = "default_preset")]
    pub default_encode_preset: String,
    #[serde(default)]
    pub encode_presets: std::collections::HashMap<String, EncodePreset>,
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,
    #[serde(default)]
    pub playout: Vec<PlayoutClientConfig>,
    /// AMWA NMOS node (IS-04 Node API + IS-05) for ST 2110 receivers.
    /// Absent = disabled (DeckLink capture hosts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nmos: Option<NmosConfig>,
    /// ST 2110 receive path (DPDK). Needs `nmos` (routes and leg interfaces come from it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub st2110: Option<St2110Config>,
}

/// DPDK receive path for the NMOS receivers. The ports are the netdevs of
/// `nmos.interfaces`; mlx5 runs bifurcated in flow-isolation mode, so the
/// kernel keeps PTP and everything else.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct St2110Config {
    /// CPU for the DPDK main lcore / receive thread (pick one on the NIC's NUMA node).
    pub rx_cpu: u32,
    /// All receive cores, if more than one is needed (each busy-polls its
    /// share of the streams; ~2 1080p50 inputs per core). The first is the
    /// DPDK main lcore. Empty = just `rx_cpu`. Same NUMA node as the NIC.
    #[serde(default)]
    pub rx_cpus: Vec<u32>,
    /// Hugepage memory to reserve on the NIC's NUMA node, MB.
    #[serde(default = "default_st2110_socket_mem")]
    pub socket_mem_mb: u32,
    /// RX queues per port = max concurrent streams (video and audio each take one).
    #[serde(default = "default_st2110_queues")]
    pub queues: u16,
    /// Also join the groups on the kernel netdev (registers the multicast MAC;
    /// SDN fabrics route without it).
    #[serde(default = "default_true")]
    pub igmp_join: bool,
    /// Write a 1 fps JPEG per active video receiver to `{hls_dir}/st2110/rx{N}.jpg`.
    #[serde(default = "default_true")]
    pub snapshots: bool,
    /// Extra EAL arguments, appended as-is.
    #[serde(default)]
    pub eal_args: Vec<String>,
    /// Core for the transmit thread (senders in `nmos.senders`); same NUMA
    /// node as the NIC, not one of `rx_cpus`. Required when there are senders.
    #[serde(default)]
    pub tx_cpu: Option<u32>,
    /// Transmit cores, one thread each; sender streams are spread over them
    /// (a 1080p50 stream is ~216k packets/s per leg). Same rules as `tx_cpu`.
    /// Empty = just `tx_cpu`.
    #[serde(default)]
    pub tx_cpus: Vec<u32>,
    /// mlx5 send-scheduling granularity, ns (`tx_pp` devarg; 500..1_000_000).
    /// Packets leave at their ST 2110-21 times, paced by the NIC. 0 = no
    /// hardware pacing (software timing only; not 2110-21 compliant).
    #[serde(default = "default_st2110_tx_pp")]
    pub tx_pp_ns: u32,
    /// With hardware pacing: a packet gets its own send time only when it is
    /// due at least this long after the last timed packet of its stream; the
    /// ones in between follow it back to back. 0 = every packet is timed.
    /// The NIC's scheduler is the limit at ~6 Mpps per port; 6000 halves its
    /// work for 1080p50 (timed pairs, still ST 2110-21 narrow: CMAX ≥ 4).
    #[serde(default)]
    pub tx_ts_gap_ns: u32,
    /// How video senders are paced. `timestamps`: send scheduling (tx_pp),
    /// every packet (or pair, `tx_ts_gap_ns`) carries its send time (the
    /// ConnectX-6 Dx scheduler tops out near 6 Mpps a port). `rate`: no
    /// tx_pp; each video queue gets a hardware rate limit (one packet per
    /// TRS), and the first packet of each frame or field is held in software
    /// until its time on the NIC (PTP) clock. Audio is then sent on software
    /// timing. On ConnectX-6 Dx a rate limit cannot be combined with send
    /// scheduling, hence no tx_pp. Needs DPDK 26.07 or later (mlx5 per-queue
    /// rate limit).
    #[serde(default)]
    pub tx_pacing: TxPacing,
    /// `rate` pacing: added to the computed rate, % (default 1). Keep it
    /// under ~2.5: a frame may finish at most the build-ahead (500 µs) early.
    #[serde(default = "default_st2110_tx_rate_margin")]
    pub tx_rate_margin_pct: f64,
    /// Extra mlx5 devargs for both ports, e.g.
    /// `tx_burst_bound=2600,tx_typical_pkt_sz=1266` (DPDK 26.07+).
    #[serde(default)]
    pub tx_devargs: Option<String>,
    /// Publish received inputs as MXL flows in a shared-memory domain, for
    /// other processes on this host. Needs a build with `--features mxl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mxl: Option<MxlConfig>,
}

/// See `St2110Config::tx_pacing`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TxPacing {
    #[default]
    Timestamps,
    Rate,
}

fn default_st2110_tx_rate_margin() -> f64 {
    1.0
}

impl St2110Config {
    /// The transmit cores: `tx_cpus`, else `tx_cpu`.
    pub fn tx_cores(&self) -> Vec<u32> {
        if self.tx_cpus.is_empty() { self.tx_cpu.into_iter().collect() } else { self.tx_cpus.clone() }
    }
}

/// MXL (EBU DMF Media eXchange Layer) output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MxlConfig {
    /// Domain directory, on tmpfs (e.g. `/dev/shm/mxl`). Created if missing.
    pub domain: PathBuf,
    /// The MXL SDK shared library (`libmxl.so`), loaded at start.
    pub library: PathBuf,
    /// `libmxl-fabrics.so`, loaded when an `mxl-send` module first starts.
    /// Default: next to `library`, or `fabrics/ofi/` below it (SDK build tree).
    #[serde(default)]
    pub fabrics_library: Option<PathBuf>,
    /// Receiver devices whose video and audio are published.
    #[serde(default)]
    pub inputs: Vec<u32>,
    /// Sender devices whose video and audio (what they send, e.g. a
    /// multiviewer) are published.
    #[serde(default)]
    pub outputs: Vec<u32>,
}

fn default_st2110_tx_pp() -> u32 {
    500
}

fn default_st2110_socket_mem() -> u32 {
    2048
}
fn default_st2110_queues() -> u16 {
    16
}
fn default_true() -> bool {
    true
}

/// NMOS node presented to the facility controller (TFC). Mirrors how a
/// Blackmagic DeckLink IP 100G card presents itself: one node, N devices,
/// video/audio/data receivers per device, two legs (ST 2022-7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NmosConfig {
    /// Addresses the Node + Connection API listen on, e.g. `["10.199.2.142:80"]`.
    pub bind: Vec<String>,
    /// Host advertised in the node's `api.endpoints` / `href` (usually the red leg IP).
    pub api_host: String,
    #[serde(default = "default_nmos_port")]
    pub api_port: u16,
    #[serde(default = "default_nmos_node_label")]
    pub node_label: String,
    #[serde(default = "default_nmos_hostname")]
    pub hostname: String,
    /// Device labels are `"{device_label_prefix} (N)"`.
    #[serde(default = "default_nmos_device_prefix")]
    pub device_label_prefix: String,
    #[serde(default = "default_nmos_device_count")]
    pub device_count: u32,
    /// Seed for stable UUIDv5 resource ids. Changing it changes every id TFC knows.
    #[serde(default)]
    pub id_seed: Option<String>,
    /// Media legs in order: primary (red) first, secondary (blue) second.
    pub interfaces: Vec<NmosInterface>,
    #[serde(default = "default_nmos_ptp_domain")]
    pub ptp_domain: u8,
    /// ptp4l management sockets to read clock state from (first that answers wins).
    #[serde(default)]
    pub ptp_uds: Vec<String>,
    /// IS-05 staged/active state, persisted so routes survive restarts.
    #[serde(default = "default_nmos_state_file")]
    pub state_file: PathBuf,
    /// ST 2110 senders (a video + an audio sender on device N, like a
    /// DeckLink IP output). Sent by the `st2110` transmit path.
    #[serde(default)]
    pub senders: Vec<NmosSender>,
}

/// One output: what it plays out and where to by default (IS-05 `auto`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NmosSender {
    /// Device number (1-based) the senders appear on.
    pub device: u32,
    /// `test` (bars, tone, ident + time), `channel:N` (channel N's picture
    /// and sound), `tc:N` (channel N with timecode), `multiview` or
    /// `playback` (files from the media library).
    #[serde(default = "default_sender_source")]
    pub source: String,
    /// Text on the test signal; default `"{node_label} TX {device}"`.
    #[serde(default)]
    pub ident: Option<String>,
    /// Video destination groups, one per leg (red, blue).
    pub video_multicast: Vec<String>,
    #[serde(default = "default_sender_video_port")]
    pub video_port: u16,
    /// Audio destination groups, one per leg.
    pub audio_multicast: Vec<String>,
    #[serde(default = "default_sender_audio_port")]
    pub audio_port: u16,
    /// Audio channels (L24, 48 kHz, 125 µs packets).
    #[serde(default = "default_sender_audio_channels")]
    pub audio_channels: u16,
    /// Video format, e.g. `1080i50` or `1080p50` (default 1080p50). Senders
    /// that play out an input (`channel:N`, `tc:N`) follow the input instead.
    #[serde(default)]
    pub video_format: Option<String>,
    /// Send from start-up until a controller says otherwise (IS-05 master_enable).
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_sender_source() -> String {
    "test".into()
}
fn default_sender_video_port() -> u16 {
    20000
}
fn default_sender_audio_port() -> u16 {
    30000
}
fn default_sender_audio_channels() -> u16 {
    16
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NmosInterface {
    /// NMOS interface name, e.g. `100G_QSFPA`.
    pub name: String,
    /// Linux netdev, e.g. `ens6f0np0` (MAC → chassis_id / port_id).
    pub netdev: String,
    /// Leg IP (IS-05 `interface_ip`).
    pub ip: String,
}

fn default_nmos_port() -> u16 {
    80
}
fn default_nmos_node_label() -> String {
    "ROC Media Engine (1)".into()
}
fn default_nmos_hostname() -> String {
    "ROC-Media-Engine-1".into()
}
fn default_nmos_device_prefix() -> String {
    "ROC Media Engine".into()
}
fn default_nmos_device_count() -> u32 {
    8
}
fn default_nmos_ptp_domain() -> u8 {
    127
}
fn default_nmos_state_file() -> PathBuf {
    PathBuf::from("nmos-state.json")
}

fn default_bind() -> String {
    "0.0.0.0:8080".into()
}
fn default_recordings_dir() -> PathBuf {
    PathBuf::from("./recordings")
}
fn default_preview_dir() -> PathBuf {
    PathBuf::from("./preview")
}
fn default_hls_dir() -> PathBuf {
    PathBuf::from("/opt/applications/roc-media-engine/hls")
}
fn default_public_host() -> String {
    "127.0.0.1".into()
}
fn default_max_nvenc() -> usize {
    8
}
fn default_preset() -> String {
    "hq".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncodePreset {
    pub label: String,
    #[serde(default = "default_video_codec")]
    pub video_codec: String,
    pub video_bitrate: String,
    #[serde(default)]
    pub video_maxrate: Option<String>,
    #[serde(default)]
    pub video_bufsize: Option<String>,
    #[serde(default = "default_video_preset")]
    pub video_preset: String,
    #[serde(default = "default_gop")]
    pub video_gop: u32,
    #[serde(default = "default_audio_bitrate")]
    pub audio_bitrate: String,
    #[serde(default = "default_audio_channels")]
    pub audio_channels: u32,
}

impl EncodePreset {
    /// Map FFmpeg-oriented codec/preset ids (from Go UI) onto GST nvh264enc/nvh265enc values.
    pub fn normalize_for_gst(&mut self) {
        self.video_codec = map_video_codec(&self.video_codec);
        self.video_preset = map_nvenc_preset(&self.video_preset);
        if self.video_gop == 0 {
            self.video_gop = default_gop();
        }
        if self.audio_channels == 0 {
            self.audio_channels = default_audio_channels();
        }
        if self.audio_bitrate.trim().is_empty() {
            self.audio_bitrate = default_audio_bitrate();
        }
    }
}

impl EncodePreset {
    /// Normalize and check a preset coming from the editor. Rules per family:
    /// NVENC (proxy/SRT): 0.5–100 Mbit/s, GOP 1–300, audio 2/4/8 channels (1/2/4 AAC pairs).
    /// DNxHD: class sq/hq/hqx, intra-only (bitrate follows the signal format).
    /// ProRes: profile proxy/lt/standard/hq, intra-only.
    pub fn validate(&mut self) -> Result<()> {
        self.normalize_for_gst();
        self.label = self.label.trim().to_string();
        let codec = self.video_codec.clone();
        if is_mezz_codec(&codec) {
            self.video_gop = 1;
            self.video_maxrate = None;
            self.video_bufsize = None;
            let p = self.video_preset.trim().to_ascii_lowercase();
            if codec.contains("dnx") {
                self.video_preset = if p.contains("hqx") {
                    "hqx"
                } else if p.contains("hq") {
                    "hq"
                } else if p.contains("sq") || p.is_empty() {
                    "sq"
                } else {
                    bail!("DNxHD class must be sq, hq or hqx (got `{p}`)")
                }
                .into();
                self.video_bitrate = match self.video_preset.as_str() {
                    "sq" => "120M",
                    _ => "185M",
                }
                .into();
            } else {
                let prof = parse_prores_profile(&p);
                if prof.starts_with("4444") {
                    bail!("ProRes 4444 is not supported; use proxy, lt, standard or hq");
                }
                self.video_preset = prof.into();
                self.video_bitrate = match prof {
                    "proxy" => "45M",
                    "lt" => "102M",
                    "hq" => "220M",
                    _ => "147M",
                }
                .into();
            }
            return Ok(());
        }
        let rate = parse_rate_bps(&self.video_bitrate)
            .ok_or_else(|| anyhow::anyhow!("video bitrate `{}` is not a rate like 8M or 6500k", self.video_bitrate))?;
        if !(500_000..=100_000_000).contains(&rate) {
            bail!("video bitrate must be 0.5–100 Mbit/s for NVENC");
        }
        for (name, v) in [("maxrate", &mut self.video_maxrate), ("bufsize", &mut self.video_bufsize)] {
            if v.as_deref().map(|s| s.trim().is_empty()).unwrap_or(false) {
                *v = None;
            }
            if let Some(s) = v.as_deref() {
                let r = parse_rate_bps(s).ok_or_else(|| anyhow::anyhow!("{name} `{s}` is not a rate"))?;
                if name == "maxrate" && r < rate {
                    bail!("maxrate must be at least the video bitrate");
                }
            }
        }
        if !(1..=300).contains(&self.video_gop) {
            bail!("GOP must be 1–300 frames");
        }
        self.audio_channels = match self.audio_channels {
            0..=2 => 2,
            3..=4 => 4,
            _ => 8,
        };
        let a = parse_rate_bps(&self.audio_bitrate)
            .ok_or_else(|| anyhow::anyhow!("audio bitrate `{}` is not a rate like 192k", self.audio_bitrate))?;
        if !(64_000..=512_000).contains(&a) {
            bail!("audio bitrate must be 64–512 kbit/s per stereo pair");
        }
        Ok(())
    }
}

/// `8M`, `6500k`, `1.5M`, `12000000` → bits per second.
pub fn parse_rate_bps(raw: &str) -> Option<u64> {
    let s = raw.trim().to_ascii_lowercase();
    let s = s.trim_end_matches("bps").trim_end_matches("/s").trim_end_matches("bit");
    let (num, mul) = match s.chars().last()? {
        'k' => (&s[..s.len() - 1], 1e3),
        'm' => (&s[..s.len() - 1], 1e6),
        'g' => (&s[..s.len() - 1], 1e9),
        _ => (s, 1.0),
    };
    let v: f64 = num.trim().parse().ok()?;
    (v.is_finite() && v > 0.0).then(|| (v * mul).round() as u64)
}

/// Retired preset ids and the built-in they were folded into.
pub const LEGACY_PRESETS: &[(&str, &str)] = &[("dnxhd_145", "dnxhd_sq"), ("dnxhd_185", "dnxhd_hq")];

/// FFmpeg / UI codec ids → GST encoder ids used in capture + REC.
pub fn map_video_codec(raw: &str) -> String {
    let c = raw.trim().to_ascii_lowercase();
    if c.is_empty() {
        return default_video_codec();
    }
    // Mezz codecs first.
    if c.contains("dnx") {
        return "avenc_dnxhd".into();
    }
    if c.contains("prores") {
        return "avenc_prores_ks".into();
    }
    if c.contains("265") || c.contains("hevc") {
        "nvh265enc".into()
    } else if c == "nvh264enc"
        || c.contains("264")
        || c == "h264_nvenc"
        || c.contains("avc")
    {
        "nvh264enc".into()
    } else {
        // Unknown (e.g. av1_nvenc): fall back to H.264 NVENC until supported.
        "nvh264enc".into()
    }
}

/// Mezz codecs encode from the raw/progressive tee on REC only; live/SRT stays NVENC.
pub fn is_mezz_codec(video_codec: &str) -> bool {
    let c = video_codec.to_ascii_lowercase();
    c.contains("dnx") || c.contains("prores")
}

/// File extension for recordings produced with this codec.
pub fn recording_extension(video_codec: &str) -> &'static str {
    let c = video_codec.to_ascii_lowercase();
    if c.contains("dnx") {
        "mxf"
    } else if c.contains("prores") {
        "mov"
    } else {
        "mp4"
    }
}

/// ProRes profile nick for `avenc_prores_ks` (`proxy` / `lt` / `standard` / `hq` / `4444`).
pub fn parse_prores_profile(preset: &str) -> &'static str {
    let p = preset.trim().to_ascii_lowercase();
    if p.contains("proxy") {
        "proxy"
    } else if p == "lt" || p.contains("_lt") || p.ends_with(" lt") || p.contains("prores_lt") {
        "lt"
    } else if p.contains("4444xq") {
        "4444xq"
    } else if p.contains("4444") {
        "4444"
    } else if p == "hq" || p.contains("prores_hq") || p.ends_with("_hq") {
        "hq"
    } else {
        // "standard", "422", "apcn" and anything unknown.
        "standard"
    }
}

/// FFmpeg NVENC `p1`–`p7` / `llhq` → GST `nvh264enc` preset enum names.
pub fn map_nvenc_preset(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => default_video_preset(),
        "p1" | "p2" | "hp" => "hp".into(),
        "p3" | "ll" | "llhq" | "low-latency-hq" => "low-latency-hq".into(),
        "llhp" | "low-latency-hp" => "low-latency-hp".into(),
        "low-latency" => "low-latency".into(),
        "p4" | "p5" | "p6" | "p7" | "hq" | "default" => "hq".into(),
        "lossless" => "lossless".into(),
        "lossless-hp" => "lossless-hp".into(),
        other => other.to_string(),
    }
}

fn default_video_codec() -> String {
    "nvh264enc".into()
}
fn default_video_preset() -> String {
    "hq".into()
}
fn default_gop() -> u32 {
    50
}
fn default_audio_bitrate() -> String {
    "192k".into()
}
fn default_audio_channels() -> u32 {
    2
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelConfig {
    pub id: u32,
    pub name: String,
    /// Live/proxy encode (NVENC → SRT/UDP/preview).
    #[serde(default)]
    pub encode_preset: Option<String>,
    /// Recording encode (may be mezz DNxHD/ProRes). Defaults to `encode_preset`.
    #[serde(default)]
    pub record_preset: Option<String>,
    /// DeckLink device name, e.g. "DeckLink IP 100G (1)"
    pub device: String,
    #[serde(default)]
    pub connection: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    /// Optional UDP MPEG-TS egress for legacy remux clients.
    #[serde(default)]
    pub udp_egress: Option<String>,
    /// Default SRT URL when STREAM is enabled (listener or caller).
    #[serde(default)]
    pub srt_url: Option<String>,
    /// ST 2110: SRT's own encode preset (default: `encode_preset`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub srt_preset: Option<String>,
    /// GPU (CUDA device index) for this channel's NVENC encode. Unset =
    /// spread by channel id over the GPUs: `(id - 1) % gpus`.
    #[serde(default)]
    pub gpu: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayoutClientConfig {
    pub id: String,
    pub name: String,
    /// DeckLink sink device name.
    pub device: String,
    #[serde(default)]
    pub format_code: Option<String>,
    #[serde(default)]
    pub srt_url: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("encode preset `{0}` not found")]
    MissingPreset(String),
    #[error("channel `{0}` not found")]
    MissingChannel(u32),
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read config {}", path.display()))?;
        let mut cfg: Config = serde_yaml::from_str(&raw)
            .with_context(|| format!("parse config {}", path.display()))?;
        if cfg.encode_presets.is_empty() {
            cfg.encode_presets = default_presets();
        } else {
            // Merge built-in mezz/NVENC presets without clobbering custom ids.
            for (id, preset) in default_presets() {
                cfg.encode_presets.entry(id).or_insert(preset);
            }
        }
        // Drop retired XAVC approximation presets (replaced by ProRes / DNxHD).
        cfg.encode_presets.retain(|id, p| {
            let c = p.video_codec.to_ascii_lowercase();
            !id.contains("xavc") && !c.contains("xavc")
        });
        for (old, new) in LEGACY_PRESETS {
            cfg.encode_presets.remove(*old);
            for ch in &mut cfg.channels {
                for slot in [&mut ch.encode_preset, &mut ch.record_preset, &mut ch.srt_preset] {
                    if slot.as_deref() == Some(*old) {
                        *slot = Some((*new).into());
                    }
                }
            }
            if cfg.default_encode_preset == *old {
                cfg.default_encode_preset = (*new).into();
            }
        }
        for p in cfg.encode_presets.values_mut() {
            if let Some(l) = p.label.strip_suffix(" (experimental)") {
                p.label = l.to_string();
            }
        }
        for ch in &mut cfg.channels {
            if ch
                .record_preset
                .as_deref()
                .map(|s| s.contains("xavc"))
                .unwrap_or(false)
            {
                ch.record_preset = Some("dnxhd_hq".into());
            }
        }
        for p in cfg.encode_presets.values_mut() {
            p.normalize_for_gst();
        }
        Ok(cfg)
    }

    /// Atomically rewrite `config.yaml` (presets / channel assignments).
    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let yaml = serde_yaml::to_string(self).context("serialize config")?;
        let tmp = path.with_extension("yaml.tmp");
        fs::write(&tmp, yaml).with_context(|| format!("write {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("rename {}", path.display()))?;
        Ok(())
    }

    pub fn example() -> Self {
        Self {
            bind: default_bind(),
            recordings_dir: default_recordings_dir(),
            preview_dir: default_preview_dir(),
            hls_dir: default_hls_dir(),
            public_host: default_public_host(),
            max_nvenc_sessions: default_max_nvenc(),
            gpus: None,
            default_encode_preset: default_preset(),
            encode_presets: default_presets(),
            channels: (1..=8)
                .map(|id| ChannelConfig {
                    id,
                    name: format!("Channel {id}"),
                    encode_preset: Some("hq".into()),
                    record_preset: Some("hq".into()),
                    device: format!("DeckLink IP 100G ({id})"),
                    connection: None,
                    mode: Some("auto".into()),
                    udp_egress: Some(format!(
                        "udp://239.255.28.{id}:{}?pkt_size=1316&reuse=1&ttl=1",
                        21000 + id
                    )),
                    srt_url: Some(format!("srt://0.0.0.0:{}?mode=listener", 9100 + id)),
                    srt_preset: None,
                    gpu: None,
                })
                .collect(),
            playout: (1..=8)
                .map(|id| PlayoutClientConfig {
                    id: format!("decode-{id}"),
                    name: format!("Decode {id}"),
                    device: format!("DeckLink IP 100G ({id})"),
                    format_code: Some("auto".into()),
                    srt_url: None,
                })
                .collect(),
            nmos: None,
            st2110: None,
        }
    }

    /// Live/proxy preset id (SRT/UDP/preview).
    pub fn encode_preset_id_for_channel<'a>(&'a self, ch: &'a ChannelConfig) -> &'a str {
        ch.encode_preset
            .as_deref()
            .unwrap_or(&self.default_encode_preset)
    }

    /// REC preset id (falls back to encode/proxy preset).
    pub fn record_preset_id_for_channel<'a>(&'a self, ch: &'a ChannelConfig) -> &'a str {
        ch.record_preset
            .as_deref()
            .or(ch.encode_preset.as_deref())
            .unwrap_or(&self.default_encode_preset)
    }

    pub fn preset_for_channel(&self, ch: &ChannelConfig) -> Result<&EncodePreset, ConfigError> {
        let id = self.encode_preset_id_for_channel(ch);
        self.encode_presets
            .get(id)
            .ok_or_else(|| ConfigError::MissingPreset(id.to_string()))
    }

    pub fn record_preset_for_channel(&self, ch: &ChannelConfig) -> Result<&EncodePreset, ConfigError> {
        let id = self.record_preset_id_for_channel(ch);
        self.encode_presets
            .get(id)
            .ok_or_else(|| ConfigError::MissingPreset(id.to_string()))
    }

    pub fn channel(&self, id: u32) -> Result<&ChannelConfig, ConfigError> {
        self.channels
            .iter()
            .find(|c| c.id == id)
            .ok_or(ConfigError::MissingChannel(id))
    }
}

fn default_presets() -> std::collections::HashMap<String, EncodePreset> {
    let mut m = std::collections::HashMap::new();
    m.insert(
        "proxy".into(),
        EncodePreset {
            label: "Proxy 4 Mbit".into(),
            video_codec: "nvh264enc".into(),
            video_bitrate: "4M".into(),
            video_maxrate: Some("5M".into()),
            video_bufsize: Some("8M".into()),
            video_preset: "low-latency-hq".into(),
            video_gop: 50,
            audio_bitrate: "128k".into(),
            audio_channels: 2,
        },
    );
    m.insert(
        "hq".into(),
        EncodePreset {
            label: "HQ 12 Mbit".into(),
            video_codec: "nvh264enc".into(),
            video_bitrate: "12M".into(),
            video_maxrate: Some("14M".into()),
            video_bufsize: Some("20M".into()),
            video_preset: "low-latency-hq".into(),
            video_gop: 50,
            audio_bitrate: "192k".into(),
            // Stereo default; 8ch (4×AAC) deferred until REC/SRT path is stable.
            audio_channels: 2,
        },
    );
    m.insert(
        "mezz".into(),
        EncodePreset {
            label: "Mezz 20 Mbit".into(),
            video_codec: "nvh264enc".into(),
            video_bitrate: "20M".into(),
            video_maxrate: Some("24M".into()),
            video_bufsize: Some("40M".into()),
            video_preset: "hq".into(),
            video_gop: 50,
            audio_bitrate: "256k".into(),
            audio_channels: 2,
        },
    );
    m.insert(
        "hq_hevc".into(),
        EncodePreset {
            label: "HQ HEVC 8 Mbit".into(),
            video_codec: "nvh265enc".into(),
            video_bitrate: "8M".into(),
            video_maxrate: Some("10M".into()),
            video_bufsize: Some("16M".into()),
            video_preset: "low-latency-hq".into(),
            video_gop: 50,
            audio_bitrate: "192k".into(),
            audio_channels: 2,
        },
    );
    m.insert(
        "mezz_hevc".into(),
        EncodePreset {
            label: "Mezz HEVC 14 Mbit".into(),
            video_codec: "nvh265enc".into(),
            video_bitrate: "14M".into(),
            video_maxrate: Some("16M".into()),
            video_bufsize: Some("28M".into()),
            video_preset: "hq".into(),
            video_gop: 50,
            audio_bitrate: "256k".into(),
            audio_channels: 2,
        },
    );
    // Mezz REC (raw tee + NTP/RTC timecode). Live/SRT still uses NVENC proxy.
    // video_preset is the DNxHD class: sq | hq | hqx (bitrate follows live signal).
    m.insert(
        "dnxhd_sq".into(),
        EncodePreset {
            label: "DNxHD SQ".into(),
            video_codec: "avenc_dnxhd".into(),
            video_bitrate: "120M".into(),
            video_maxrate: None,
            video_bufsize: None,
            video_preset: "sq".into(),
            video_gop: 1,
            audio_bitrate: "384k".into(),
            audio_channels: 8,
        },
    );
    m.insert(
        "dnxhd_hq".into(),
        EncodePreset {
            label: "DNxHD HQ".into(),
            video_codec: "avenc_dnxhd".into(),
            video_bitrate: "185M".into(),
            video_maxrate: None,
            video_bufsize: None,
            video_preset: "hq".into(),
            video_gop: 1,
            audio_bitrate: "384k".into(),
            audio_channels: 8,
        },
    );
    m.insert(
        "dnxhd_hqx".into(),
        EncodePreset {
            label: "DNxHD HQX (10-bit)".into(),
            video_codec: "avenc_dnxhd".into(),
            video_bitrate: "185M".into(),
            video_maxrate: None,
            video_bufsize: None,
            video_preset: "hqx".into(),
            video_gop: 1,
            audio_bitrate: "384k".into(),
            audio_channels: 8,
        },
    );
    // ProRes mezz REC → QuickTime (.mov). video_preset = encoder profile nick.
    m.insert(
        "prores_proxy".into(),
        EncodePreset {
            label: "ProRes Proxy".into(),
            video_codec: "avenc_prores_ks".into(),
            video_bitrate: "45M".into(),
            video_maxrate: None,
            video_bufsize: None,
            video_preset: "proxy".into(),
            video_gop: 1,
            audio_bitrate: "384k".into(),
            audio_channels: 8,
        },
    );
    m.insert(
        "prores_lt".into(),
        EncodePreset {
            label: "ProRes LT".into(),
            video_codec: "avenc_prores_ks".into(),
            video_bitrate: "102M".into(),
            video_maxrate: None,
            video_bufsize: None,
            video_preset: "lt".into(),
            video_gop: 1,
            audio_bitrate: "384k".into(),
            audio_channels: 8,
        },
    );
    m.insert(
        "prores_422".into(),
        EncodePreset {
            label: "ProRes 422".into(),
            video_codec: "avenc_prores_ks".into(),
            video_bitrate: "147M".into(),
            video_maxrate: None,
            video_bufsize: None,
            video_preset: "standard".into(),
            video_gop: 1,
            audio_bitrate: "384k".into(),
            audio_channels: 8,
        },
    );
    m.insert(
        "prores_hq".into(),
        EncodePreset {
            label: "ProRes HQ".into(),
            video_codec: "avenc_prores_ks".into(),
            video_bitrate: "220M".into(),
            video_maxrate: None,
            video_bufsize: None,
            video_preset: "hq".into(),
            video_gop: 1,
            audio_bitrate: "384k".into(),
            audio_channels: 8,
        },
    );
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nvenc(audio: u32) -> EncodePreset {
        EncodePreset {
            label: " Proxy ".into(),
            video_codec: "h264_nvenc".into(),
            video_bitrate: "6500k".into(),
            video_maxrate: Some("".into()),
            video_bufsize: None,
            video_preset: "p4".into(),
            video_gop: 50,
            audio_bitrate: "128k".into(),
            audio_channels: audio,
        }
    }

    #[test]
    fn rates_parse() {
        assert_eq!(parse_rate_bps("8M"), Some(8_000_000));
        assert_eq!(parse_rate_bps("6500k"), Some(6_500_000));
        assert_eq!(parse_rate_bps("1.5m"), Some(1_500_000));
        assert_eq!(parse_rate_bps("12000000"), Some(12_000_000));
        assert_eq!(parse_rate_bps("8Mbit/s"), Some(8_000_000));
        assert_eq!(parse_rate_bps("8 Mbps"), Some(8_000_000));
        assert_eq!(parse_rate_bps("fast"), None);
    }

    #[test]
    fn validate_snaps_proxy_audio_and_checks_rates() {
        for (inp, out) in [(1, 2), (2, 2), (3, 4), (4, 4), (6, 8), (16, 8)] {
            let mut p = nvenc(inp);
            p.validate().unwrap();
            assert_eq!(p.audio_channels, out);
            assert_eq!(p.video_codec, "nvh264enc");
            assert_eq!(p.video_maxrate, None);
            assert_eq!(p.label, "Proxy");
        }
        let mut p = nvenc(2);
        p.video_bitrate = "200M".into();
        assert!(p.validate().is_err());
        let mut p = nvenc(2);
        p.video_maxrate = Some("4M".into());
        assert!(p.validate().is_err());
    }

    #[test]
    fn validate_mezz_classes() {
        let mut p = nvenc(2);
        p.video_codec = "dnxhd".into();
        p.video_preset = "HQX".into();
        p.video_gop = 50;
        p.validate().unwrap();
        assert_eq!((p.video_codec.as_str(), p.video_preset.as_str(), p.video_gop), ("avenc_dnxhd", "hqx", 1));
        p.video_preset = "ultra".into();
        assert!(p.validate().is_err());
        let mut p = nvenc(2);
        p.video_codec = "prores".into();
        p.video_preset = "422".into();
        p.validate().unwrap();
        assert_eq!(p.video_preset, "standard");
        p.video_preset = "4444".into();
        assert!(p.validate().is_err());
    }

    #[test]
    fn example_has_eight_channels() {
        let cfg = Config::example();
        assert_eq!(cfg.channels.len(), 8);
        assert!(cfg.encode_presets.contains_key("hq"));
    }

    #[test]
    fn maps_ffmpeg_codec_and_preset() {
        assert_eq!(map_video_codec("h264_nvenc"), "nvh264enc");
        assert_eq!(map_video_codec("hevc_nvenc"), "nvh265enc");
        assert_eq!(map_video_codec("dnxhd"), "avenc_dnxhd");
        assert_eq!(map_video_codec("avenc_dnxhd"), "avenc_dnxhd");
        assert_eq!(map_video_codec("prores"), "avenc_prores_ks");
        assert_eq!(map_video_codec("avenc_prores_ks"), "avenc_prores_ks");
        assert!(is_mezz_codec("avenc_dnxhd"));
        assert!(is_mezz_codec("avenc_prores_ks"));
        assert!(!is_mezz_codec("nvh264enc"));
        assert_eq!(recording_extension("avenc_dnxhd"), "mxf");
        assert_eq!(recording_extension("avenc_prores_ks"), "mov");
        assert_eq!(recording_extension("nvh264enc"), "mp4");
        assert_eq!(parse_prores_profile("hq"), "hq");
        assert_eq!(parse_prores_profile("prores_422"), "standard");
        assert_eq!(parse_prores_profile("lt"), "lt");
        assert_eq!(map_nvenc_preset("p4"), "hq");
        assert_eq!(map_nvenc_preset("p1"), "hp");
        assert_eq!(map_nvenc_preset("llhq"), "low-latency-hq");
        assert_eq!(map_nvenc_preset("low-latency-hq"), "low-latency-hq");
        let mut p = EncodePreset {
            label: "t".into(),
            video_codec: "h264_nvenc".into(),
            video_bitrate: "12M".into(),
            video_maxrate: None,
            video_bufsize: None,
            video_preset: "p4".into(),
            video_gop: 50,
            audio_bitrate: "192k".into(),
            audio_channels: 2,
        };
        p.normalize_for_gst();
        assert_eq!(p.video_codec, "nvh264enc");
        assert_eq!(p.video_preset, "hq");
    }
}
