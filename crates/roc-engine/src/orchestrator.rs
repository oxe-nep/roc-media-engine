use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use roc_config::{ChannelConfig, Config, EncodePreset};
use roc_devices::DeviceProbeReport;
use roc_pipelines::{
    ChannelSnapshot, PipelineBackend, PlayoutSnapshot, RecordingRole,
};

fn stamp_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86400;
    let tod = secs % 86400;
    let h = tod / 3600;
    let m = (tod % 3600) / 60;
    let s = tod % 60;
    format!("epoch{days}_{h:02}{m:02}{s:02}")
}

fn sanitize_category(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() || raw == "_unsorted" {
        return "_unsorted".into();
    }
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
            ' ' => '_',
            _ => '_',
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').to_string();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "_unsorted".into()
    } else {
        cleaned
    }
}

/// Basic sanity for an explicit recording file path: absolute, no `..`/`.`
/// components, no control characters. Callers decide which root it must be in.
pub fn check_recording_path(path: &std::path::Path) -> Result<()> {
    use std::path::Component;
    if !path.is_absolute() {
        bail!("recording path must be absolute");
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        bail!("recording path must not contain '..' or '.'");
    }
    if path.to_string_lossy().chars().any(|c| c.is_control()) {
        bail!("recording path contains control characters");
    }
    Ok(())
}

pub struct Orchestrator {
    pub cfg: Config,
    /// Path to `config.yaml` — presets / channel assignments are written back here.
    config_path: PathBuf,
    backend: Arc<dyn PipelineBackend>,
    /// Runtime encode presets (seeded from YAML; mutable via API).
    presets: Mutex<HashMap<String, EncodePreset>>,
    /// Channels (seeded from YAML; added / changed / removed via API).
    channels: Mutex<Vec<ChannelConfig>>,
}

impl Orchestrator {
    /// File extension for a REC role. Proxy is always the encoded bitstream in
    /// an MP4 container; HQ follows the channel's record preset (.mp4 / .mxf / .mov).
    pub fn recording_ext_for(&self, id: u32, role: RecordingRole) -> &'static str {
        if role == RecordingRole::Proxy {
            return "mp4";
        }
        let preset_id = self
            .backend
            .channel_snapshot(id)
            .ok()
            .map(|c| {
                if c.record_preset.is_empty() {
                    c.encode_preset
                } else {
                    c.record_preset
                }
            })
            .or_else(|| {
                self.channel_config(id).ok().map(|c| {
                    self.cfg.record_preset_id_for_channel(&c).to_string()
                })
            })
            .unwrap_or_else(|| self.cfg.default_encode_preset.clone());
        let codec = self
            .presets
            .lock()
            .get(&preset_id)
            .map(|p| p.video_codec.clone())
            .unwrap_or_else(|| "nvh264enc".into());
        roc_config::recording_extension(&codec)
    }

    pub fn new(
        cfg: Config,
        backend: Arc<dyn PipelineBackend>,
        config_path: PathBuf,
    ) -> Result<Self> {
        for ch in &cfg.channels {
            let encode = cfg.preset_for_channel(ch)?;
            let record = cfg.record_preset_for_channel(ch)?;
            backend.ensure_channel(ch, encode, record)?;
            if let Some(id) = ch.srt_preset.as_deref() {
                match cfg.encode_presets.get(id) {
                    Some(p) => backend.apply_srt_preset(ch.id, Some(id), Some(p))?,
                    None => tracing::warn!(channel = ch.id, preset = id, "SRT preset not found — using the encode preset"),
                }
            }
        }
        let presets = Mutex::new(cfg.encode_presets.clone());
        let channels = Mutex::new(cfg.channels.clone());
        Ok(Self {
            cfg,
            config_path,
            backend,
            presets,
            channels,
        })
    }

    /// Persist runtime presets + per-channel proxy/REC selection into config.yaml.
    fn persist_config(&self) {
        let mut cfg = match Config::load(&self.config_path) {
            Ok(c) => c,
            Err(err) => {
                // Fall back to in-memory cfg so we still write something useful.
                tracing::warn!(error = %err, "reload config for persist failed — using memory copy");
                self.cfg.clone()
            }
        };
        cfg.encode_presets = self.presets.lock().clone();
        // Channels: the engine owns which channels exist and their name, input and
        // SRT preset. Everything else (srt_url, udp_egress, mode, gpu, …) keeps
        // what is in the file, so hand edits made while running survive.
        let mem = self.channels.lock().clone();
        cfg.channels.retain(|c| mem.iter().any(|m| m.id == c.id));
        for m in mem {
            match cfg.channels.iter_mut().find(|c| c.id == m.id) {
                Some(c) => {
                    c.name = m.name;
                    c.device = m.device;
                    c.srt_preset = m.srt_preset;
                }
                None => cfg.channels.push(m),
            }
        }
        cfg.channels.sort_by_key(|c| c.id);
        for snap in self.backend.list_channels() {
            if let Some(ch) = cfg.channels.iter_mut().find(|c| c.id == snap.id) {
                ch.encode_preset = Some(snap.encode_preset.clone());
                ch.record_preset = Some(snap.record_preset.clone());
            }
        }
        if let Err(err) = cfg.save(&self.config_path) {
            tracing::error!(
                path = %self.config_path.display(),
                error = %err,
                "failed to persist config.yaml (presets will be lost on restart)"
            );
        }
    }

    pub fn list_presets(&self) -> Vec<(String, EncodePreset)> {
        let map = self.presets.lock();
        let mut out: Vec<_> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Upsert a full preset body (Go/FFmpeg field names accepted; normalized to GST).
    pub fn upsert_preset(
        &self,
        id: &str,
        mut preset: EncodePreset,
        create_only: bool,
    ) -> Result<EncodePreset> {
        let id = id.trim();
        if id.is_empty() {
            bail!("preset id is required");
        }
        if preset.label.trim().is_empty() {
            preset.label = id.to_string();
        }
        if preset.video_bitrate.trim().is_empty() && !roc_config::is_mezz_codec(&preset.video_codec) {
            bail!("video_bitrate is required");
        }
        preset.validate()?;
        if roc_config::is_mezz_codec(&preset.video_codec) {
            let users = self.preset_users(id);
            if !users.proxy.is_empty() || !users.srt.is_empty() || users.default {
                bail!(
                    "`{id}` is the live (proxy/SRT) encode of {} — a DNxHD/ProRes preset can only be a recording encode",
                    users.describe_live()
                );
            }
        }
        {
            let mut map = self.presets.lock();
            let exists = map.contains_key(id);
            if create_only && exists {
                bail!("encode preset `{id}` already exists");
            }
            map.insert(id.to_string(), preset.clone());
        }
        // Relunch channels already assigned to this id so bitrate/codec take effect.
        for ch in self.backend.list_channels() {
            if ch.encode_preset == id {
                if let Err(e) = self.backend.apply_encode_preset(ch.id, id, &preset) {
                    tracing::warn!(
                        channel = ch.id,
                        preset_id = id,
                        error = %e,
                        "failed to reapply updated encode preset"
                    );
                }
            }
            if self.channels.lock().iter().any(|c| c.id == ch.id && c.srt_preset.as_deref() == Some(id)) {
                if let Err(e) = self.backend.apply_srt_preset(ch.id, Some(id), Some(&preset)) {
                    tracing::warn!(channel = ch.id, preset_id = id, error = %e, "failed to reapply updated SRT preset");
                }
            }
            if ch.record_preset == id {
                if let Err(e) = self.backend.apply_record_preset(ch.id, id, &preset) {
                    tracing::warn!(
                        channel = ch.id,
                        preset_id = id,
                        error = %e,
                        "failed to reapply updated record preset"
                    );
                }
            }
        }
        self.persist_config();
        Ok(preset)
    }

    pub fn delete_preset(&self, id: &str) -> Result<()> {
        let id = id.trim();
        if id.is_empty() {
            bail!("preset id is required");
        }
        {
            let map = self.presets.lock();
            if !map.contains_key(id) {
                bail!("encode preset `{id}` not found");
            }
            if map.len() <= 1 {
                bail!("cannot delete the last encode preset");
            }
        }
        let users = self.preset_users(id);
        if !users.is_empty() {
            bail!("`{id}` is in use ({}) — move those channels to another preset first", users.describe());
        }
        self.presets.lock().remove(id);
        self.persist_config();
        Ok(())
    }

    /// Which channels use preset `id`, per role.
    pub fn preset_users(&self, id: &str) -> PresetUsers {
        let mut u = PresetUsers { default: self.cfg.default_encode_preset == id, ..Default::default() };
        for ch in self.backend.list_channels() {
            if ch.encode_preset == id {
                u.proxy.push(ch.id);
            }
            if ch.record_preset == id {
                u.rec.push(ch.id);
            }
        }
        for c in self.channels.lock().iter() {
            if c.srt_preset.as_deref() == Some(id) {
                u.srt.push(c.id);
            }
        }
        u
    }

    pub fn health(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": true,
            "service": "roc-media-engine",
            "nvenc_used": self.backend.nvenc_used(),
            "nvenc_limit": self.backend.nvenc_limit(),
            "channels": self.backend.list_channels().len(),
        })
    }

    pub fn probe(&self) -> Result<DeviceProbeReport> {
        self.backend.probe_devices()
    }

    pub fn list_channels(&self) -> Vec<ChannelSnapshot> {
        self.backend.list_channels()
    }

    /// Meter tick — peaks/status without capture adapt/relaunch.
    pub fn list_channel_meters(&self) -> Vec<ChannelSnapshot> {
        self.backend.list_channel_meters()
    }

    pub fn channel(&self, id: u32) -> Result<ChannelSnapshot> {
        self.backend.channel_snapshot(id)
    }

    pub fn start_capture(&self, id: u32) -> Result<ChannelSnapshot> {
        self.backend.start_capture(id)?;
        self.backend.channel_snapshot(id)
    }

    pub fn stop_capture(&self, id: u32) -> Result<ChannelSnapshot> {
        self.backend.stop_capture(id)?;
        self.backend.channel_snapshot(id)
    }

    /// File name (without directory) for an auto-named recording. The proxy gets a
    /// `_proxy` suffix so it never collides with an encoded HQ `.mp4` started in
    /// the same second.
    pub fn recording_file_name(
        &self,
        id: u32,
        role: RecordingRole,
        label: &str,
        stamp: &str,
    ) -> String {
        let suffix = match role {
            RecordingRole::Proxy => "_proxy",
            RecordingRole::Hq => "",
        };
        let ext = self.recording_ext_for(id, role);
        format!("{label}_ch{id}_{stamp}{suffix}.{ext}")
    }

    /// Start HQ recording (backward-compatible entry point for `start_recording`).
    pub fn start_recording(
        &self,
        id: u32,
        path: Option<String>,
        label: Option<String>,
        category: Option<String>,
    ) -> Result<ChannelSnapshot> {
        self.start_hq_recording(id, path, label, category)
    }

    pub fn start_proxy_recording(
        &self,
        id: u32,
        path: Option<String>,
        label: Option<String>,
        category: Option<String>,
    ) -> Result<ChannelSnapshot> {
        self.start_role_recording(id, RecordingRole::Proxy, path, label, category)
    }

    pub fn start_hq_recording(
        &self,
        id: u32,
        path: Option<String>,
        label: Option<String>,
        category: Option<String>,
    ) -> Result<ChannelSnapshot> {
        self.start_role_recording(id, RecordingRole::Hq, path, label, category)
    }

    /// HQ REC on the frame at/after PTP time `start_at_tai_ns` (ganged ISO).
    pub fn start_hq_recording_at(&self, id: u32, path: String, start_at_tai_ns: Option<u128>) -> Result<ChannelSnapshot> {
        let pb = PathBuf::from(&path);
        check_recording_path(&pb)?;
        if let Some(parent) = pb.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create recording parent {}", parent.display()))?;
        }
        self.backend.start_hq_recording_at(id, &path, start_at_tai_ns)?;
        self.backend.channel_snapshot(id)
    }

    /// HQ REC stop on the frame boundary at/after `at_tai_ns` (ganged stop).
    pub fn stop_hq_recording_at(&self, id: u32, at_tai_ns: Option<u128>) -> Result<ChannelSnapshot> {
        self.backend.stop_hq_recording_at(id, at_tai_ns)?;
        self.backend.channel_snapshot(id)
    }

    fn start_role_recording(
        &self,
        id: u32,
        role: RecordingRole,
        path: Option<String>,
        label: Option<String>,
        category: Option<String>,
    ) -> Result<ChannelSnapshot> {
        let path_str = if let Some(p) = path.filter(|s| !s.trim().is_empty()) {
            let pb = PathBuf::from(&p);
            check_recording_path(&pb)?;
            if let Some(parent) = pb.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create recording parent {}", parent.display()))?;
            }
            p
        } else {
            // Fallback when called without Go/UI path (soak scripts / direct API).
            let ch = self.channel_config(id)?;
            let name = crate::ui::safe_file_label(label.as_deref().unwrap_or(&ch.name));
            let stamp = stamp_now();
            let cat = sanitize_category(category.as_deref().unwrap_or("_unsorted"));
            let dir = self.cfg.recordings_dir.join(&cat);
            std::fs::create_dir_all(&dir)?;
            dir.join(self.recording_file_name(id, role, &name, &stamp))
                .to_string_lossy()
                .into_owned()
        };
        match role {
            RecordingRole::Proxy => self.backend.start_proxy_recording(id, &path_str)?,
            RecordingRole::Hq => self.backend.start_hq_recording(id, &path_str)?,
        }
        self.backend.channel_snapshot(id)
    }

    /// Stop HQ recording (backward-compatible entry point for `stop_recording`).
    pub fn stop_recording(&self, id: u32) -> Result<ChannelSnapshot> {
        self.stop_hq_recording(id)
    }

    pub fn stop_proxy_recording(&self, id: u32) -> Result<ChannelSnapshot> {
        self.backend.stop_proxy_recording(id)?;
        self.backend.channel_snapshot(id)
    }

    pub fn stop_hq_recording(&self, id: u32) -> Result<ChannelSnapshot> {
        self.backend.stop_hq_recording(id)?;
        self.backend.channel_snapshot(id)
    }

    pub fn start_srt(&self, id: u32, url: Option<String>) -> Result<ChannelSnapshot> {
        let ch = self.channel_config(id)?;
        let url = url
            .or_else(|| ch.srt_url.clone())
            .with_context(|| format!("no SRT URL for channel {id}"))?;
        if !url.starts_with("srt://") {
            bail!("SRT URL must start with srt://");
        }
        roc_pipelines::validate_srt_target(&url)?;
        self.backend.start_srt(id, &url)?;
        self.backend.channel_snapshot(id)
    }

    pub fn stop_srt(&self, id: u32) -> Result<ChannelSnapshot> {
        self.backend.stop_srt(id)?;
        self.backend.channel_snapshot(id)
    }

    pub fn start_webrtc_preview(
        &self,
        id: u32,
        pair: u8,
        signal_tx: roc_pipelines::PreviewSignalTx,
    ) -> Result<String> {
        self.backend.start_webrtc_preview(id, pair, signal_tx)
    }

    pub fn set_webrtc_answer(&self, id: u32, sdp: &str) -> Result<()> {
        self.backend.set_webrtc_answer(id, sdp)
    }

    pub fn add_webrtc_ice(&self, id: u32, sdp_mline_index: u32, candidate: &str) -> Result<()> {
        self.backend.add_webrtc_ice(id, sdp_mline_index, candidate)
    }

    pub fn stop_webrtc_preview_session(&self, id: u32, session_id: &str) -> Result<()> {
        self.backend.stop_webrtc_preview_session(id, session_id)
    }

    pub fn set_encode_preset(&self, id: u32, preset_id: &str) -> Result<ChannelSnapshot> {
        let preset = self
            .presets
            .lock()
            .get(preset_id)
            .cloned()
            .with_context(|| format!("encode preset `{preset_id}` not found"))?;
        if roc_config::is_mezz_codec(&preset.video_codec) {
            bail!("`{preset_id}` is a DNxHD/ProRes recording preset — the proxy encode must be H.264/HEVC");
        }
        self.backend
            .apply_encode_preset(id, preset_id, &preset)?;
        self.persist_config();
        self.backend.channel_snapshot(id)
    }

    pub fn set_record_preset(&self, id: u32, preset_id: &str) -> Result<ChannelSnapshot> {
        let preset = self
            .presets
            .lock()
            .get(preset_id)
            .cloned()
            .with_context(|| format!("record preset `{preset_id}` not found"))?;
        self.backend
            .apply_record_preset(id, preset_id, &preset)?;
        self.persist_config();
        self.backend.channel_snapshot(id)
    }

    pub fn list_playout(&self) -> Vec<PlayoutSnapshot> {
        let mut live = self.backend.list_playout();
        for c in &self.cfg.playout {
            if !live.iter().any(|p| p.id == c.id) {
                live.push(PlayoutSnapshot {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    status: roc_pipelines::ChannelStatus::Stopped,
                    device: c.device.clone(),
                    source: None,
                    format_code: c.format_code.clone(),
                    last_error: None,
                    audio_peaks: None,
                    position_sec: None,
                    duration_sec: None,
                });
            }
        }
        live.sort_by(|a, b| a.id.cmp(&b.id));
        live
    }

    pub fn start_playout(
        &self,
        client_id: &str,
        source: String,
        format_code: Option<String>,
    ) -> Result<PlayoutSnapshot> {
        let client = self
            .cfg
            .playout
            .iter()
            .find(|c| c.id == client_id)
            .with_context(|| format!("playout client {client_id} not in config"))?;
        let mut client = client.clone();
        if let Some(fc) = format_code.filter(|s| !s.trim().is_empty()) {
            client.format_code = Some(fc);
        }
        // `source` is interpolated into a GStreamer launch string.
        roc_pipelines::validate_playout_source(&source)?;
        self.backend.start_playout(&client, &source)?;
        self.list_playout()
            .into_iter()
            .find(|p| p.id == client_id)
            .context("playout snapshot missing after start")
    }

    pub fn stop_playout(&self, client_id: &str) -> Result<PlayoutSnapshot> {
        self.backend.stop_playout(client_id)?;
        self.list_playout()
            .into_iter()
            .find(|p| p.id == client_id)
            .context("playout snapshot missing after stop")
    }

    pub fn pause_playout(&self, client_id: &str) -> Result<PlayoutSnapshot> {
        self.backend.pause_playout(client_id)?;
        self.list_playout()
            .into_iter()
            .find(|p| p.id == client_id)
            .context("playout snapshot missing after pause")
    }

    pub fn resume_playout(&self, client_id: &str) -> Result<PlayoutSnapshot> {
        self.backend.resume_playout(client_id)?;
        self.list_playout()
            .into_iter()
            .find(|p| p.id == client_id)
            .context("playout snapshot missing after resume")
    }

    pub fn seek_playout(&self, client_id: &str, position_sec: f64) -> Result<PlayoutSnapshot> {
        self.backend.seek_playout(client_id, position_sec)?;
        self.list_playout()
            .into_iter()
            .find(|p| p.id == client_id)
            .context("playout snapshot missing after seek")
    }

    pub fn set_playout_file_control(
        &self,
        client_id: &str,
        control: roc_pipelines::PlayoutFileControl,
    ) -> Result<()> {
        self.backend.set_playout_file_control(client_id, &control)
    }

    pub fn start_tc_loop(
        &self,
        channel_id: u32,
        opts: roc_pipelines::TcLoopLaunchOpts,
    ) -> Result<roc_pipelines::TcLoopSnapshot> {
        self.backend.start_tc_loop(channel_id, &opts)?;
        self.backend
            .tc_loop_snapshot(channel_id)
            .context("TC snapshot missing after start")
    }

    pub fn stop_tc_loop(&self, channel_id: u32) -> Result<()> {
        self.backend.stop_tc_loop(channel_id)
    }

    pub fn update_tc_overlay(
        &self,
        channel_id: u32,
        fontsize: u32,
        opacity: f64,
        x: f64,
        y: f64,
        position: roc_pipelines::TcLoopPosition,
    ) -> Result<roc_pipelines::TcLoopSnapshot> {
        self.backend
            .update_tc_overlay(channel_id, fontsize, opacity, x, y, position)?;
        self.backend
            .tc_loop_snapshot(channel_id)
            .context("TC snapshot missing after overlay update")
    }

    pub fn list_tc_loops(&self) -> Vec<roc_pipelines::TcLoopSnapshot> {
        self.backend.list_tc_loops()
    }

    /// Meter tick — TC peaks without format adapt/relaunch.
    pub fn list_tc_loop_meters(&self) -> Vec<roc_pipelines::TcLoopSnapshot> {
        self.backend.list_tc_loop_meters()
    }

    pub fn tc_loop_snapshot(&self, channel_id: u32) -> Option<roc_pipelines::TcLoopSnapshot> {
        self.backend.tc_loop_snapshot(channel_id)
    }

    pub fn channel_config(&self, id: u32) -> Result<ChannelConfig> {
        self.channels
            .lock()
            .iter()
            .find(|c| c.id == id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("channel {id} not found"))
    }

    pub fn channel_configs(&self) -> Vec<ChannelConfig> {
        let mut v = self.channels.lock().clone();
        v.sort_by_key(|c| c.id);
        v
    }

    /// Add a channel (persisted in config.yaml). Capture is not started.
    pub fn add_channel(&self, ch: ChannelConfig) -> Result<ChannelConfig> {
        if ch.name.trim().is_empty() {
            bail!("channel name is empty");
        }
        if self.channels.lock().iter().any(|c| c.id == ch.id) {
            bail!("channel {} already exists", ch.id);
        }
        let encode = self.preset_or_default(ch.encode_preset.as_deref())?;
        let record = self.preset_or_default(ch.record_preset.as_deref().or(ch.encode_preset.as_deref()))?;
        self.backend.ensure_channel(&ch, &encode, &record)?;
        self.channels.lock().push(ch.clone());
        self.persist_config();
        tracing::info!(channel = ch.id, name = %ch.name, device = %ch.device, "channel added");
        Ok(ch)
    }

    /// Rename a channel or move it to another input. A running capture
    /// restarts on the new input (refused while recording).
    pub fn update_channel(&self, id: u32, name: Option<String>, device: Option<String>) -> Result<ChannelConfig> {
        let mut ch = self.channel_config(id)?;
        let moved = device.as_ref().is_some_and(|d| *d != ch.device);
        if let Some(n) = name {
            if n.trim().is_empty() {
                bail!("channel name is empty");
            }
            ch.name = n.trim().to_string();
        }
        if let Some(d) = device {
            ch.device = d;
        }
        let snap = self.backend.channel_snapshot(id)?;
        if moved && (snap.proxy_recording || snap.hq_recording) {
            bail!("channel {id} is recording: stop REC before changing its input");
        }
        let running = !matches!(snap.status, roc_pipelines::ChannelStatus::Stopped);
        // Resolve everything that can fail before touching the running capture.
        let encode = self.preset_or_default(Some(&snap.encode_preset))?;
        let record = self.preset_or_default(Some(&snap.record_preset))?;
        let mut stored = ch.clone();
        stored.encode_preset = Some(snap.encode_preset.clone());
        stored.record_preset = Some(snap.record_preset.clone());
        if moved && running {
            self.backend.stop_capture(id)?;
        }
        if let Err(e) = self.backend.ensure_channel(&stored, &encode, &record) {
            if moved && running {
                // Back on the old input.
                let old = self.channel_config(id)?;
                let _ = self.backend.ensure_channel(&old, &encode, &record);
                let _ = self.backend.start_capture(id);
            }
            return Err(e);
        }
        if let Some(c) = self.channels.lock().iter_mut().find(|c| c.id == id) {
            *c = stored.clone();
        }
        if moved && running {
            self.backend.start_capture(id)?;
        }
        self.persist_config();
        tracing::info!(channel = id, name = %stored.name, device = %stored.device, "channel changed");
        Ok(stored)
    }

    /// Remove a channel (refused while recording).
    pub fn remove_channel(&self, id: u32) -> Result<()> {
        let snap = self.backend.channel_snapshot(id)?;
        if snap.proxy_recording || snap.hq_recording {
            bail!("channel {id} is recording: stop REC before removing it");
        }
        self.backend.remove_channel(id)?;
        self.channels.lock().retain(|c| c.id != id);
        self.persist_config();
        tracing::info!(channel = id, "channel removed");
        Ok(())
    }

    /// SRT's own encode preset for channel `id` (`None` = the encode preset).
    pub fn set_srt_preset(&self, id: u32, preset_id: Option<String>) -> Result<ChannelSnapshot> {
        let preset_id = preset_id.filter(|s| !s.trim().is_empty());
        let preset = match &preset_id {
            Some(p) => {
                let pr = self.presets.lock().get(p).cloned().with_context(|| format!("preset `{p}` not found"))?;
                if roc_config::is_mezz_codec(&pr.video_codec) {
                    bail!("`{p}` is a DNxHD/ProRes recording preset — SRT must use H.264/HEVC");
                }
                Some(pr)
            }
            None => None,
        };
        self.backend.apply_srt_preset(id, preset_id.as_deref(), preset.as_ref())?;
        if let Some(c) = self.channels.lock().iter_mut().find(|c| c.id == id) {
            c.srt_preset = preset_id;
        }
        self.persist_config();
        self.backend.channel_snapshot(id)
    }

    fn preset_or_default(&self, id: Option<&str>) -> Result<EncodePreset> {
        let presets = self.presets.lock();
        let id = id.filter(|s| !s.is_empty()).unwrap_or(&self.cfg.default_encode_preset);
        presets
            .get(id)
            .or_else(|| presets.get(&self.cfg.default_encode_preset))
            .cloned()
            .with_context(|| format!("encode preset `{id}` not found"))
    }

    pub fn playout_config(&self, client_id: &str) -> Option<&roc_config::PlayoutClientConfig> {
        self.cfg.playout.iter().find(|c| c.id == client_id)
    }
}

/// Channels using an encode preset, per role (see [`Orchestrator::preset_users`]).
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct PresetUsers {
    pub proxy: Vec<u32>,
    pub srt: Vec<u32>,
    pub rec: Vec<u32>,
    /// The fallback encode for channels without their own.
    pub default: bool,
}

impl PresetUsers {
    pub fn is_empty(&self) -> bool {
        self.proxy.is_empty() && self.srt.is_empty() && self.rec.is_empty() && !self.default
    }

    fn list(role: &str, ids: &[u32]) -> Option<String> {
        (!ids.is_empty()).then(|| {
            let ids: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
            format!("{role} on RX {}", ids.join(", "))
        })
    }

    pub fn describe_live(&self) -> String {
        let mut parts: Vec<String> =
            [Self::list("proxy", &self.proxy), Self::list("SRT", &self.srt)].into_iter().flatten().collect();
        if self.default {
            parts.push("the default encode".into());
        }
        parts.join("; ")
    }

    pub fn describe(&self) -> String {
        let live = self.describe_live();
        let rec = Self::list("recording", &self.rec);
        match (live.is_empty(), rec) {
            (true, Some(r)) => r,
            (false, Some(r)) => format!("{live}; {r}"),
            (_, None) => live,
        }
    }
}
