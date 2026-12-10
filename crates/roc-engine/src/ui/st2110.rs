//! ST 2110 outputs as the UI manages them: what each sender device plays
//! out, its video format and its playlist. Kept in `st2110-outputs.json` so
//! they come back after an engine restart.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use roc_nmos::senders::VideoMode;
use roc_nmos::NmosNode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::orchestrator::Orchestrator;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OutputState {
    /// Source set in the UI (else the config's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Format set in the UI, e.g. `1080i50` (else the config's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Video delay (input sources), ms; audio follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u64>,
    /// What the player was playing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist: Option<Playlist>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    /// Media library ids.
    pub media: Vec<String>,
    #[serde(default)]
    pub index: usize,
    #[serde(default)]
    pub looping: bool,
    #[serde(default)]
    pub paused: bool,
}

struct Store {
    path: PathBuf,
    node: Arc<NmosNode>,
    outputs: Mutex<BTreeMap<u32, OutputState>>,
}

static STORE: OnceLock<Store> = OnceLock::new();

/// Load the saved outputs and apply their sources and formats.
pub fn init(node: Arc<NmosNode>, data_dir: &Path) {
    let path = data_dir.join("st2110-outputs.json");
    let outputs: BTreeMap<u32, OutputState> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for (dev, o) in &outputs {
        if let Some(s) = &o.source {
            match roc_st2110::check_source(s) {
                Ok(()) => {
                    node.set_sender_source(*dev, Some(s.clone()));
                }
                Err(e) => tracing::warn!(device = dev, error = %e, "saved ST 2110 output source ignored"),
            }
        }
        if let Some(m) = o.format.as_deref().and_then(VideoMode::parse) {
            roc_st2110::set_sender_format(*dev, Some(m));
        }
        if let Some(ms) = o.delay_ms {
            roc_st2110::delay::set_sender_delay(*dev, ms);
        }
    }
    let _ = STORE.set(Store { path, node, outputs: Mutex::new(outputs) });
}

fn store() -> Result<&'static Store, String> {
    STORE.get().ok_or_else(|| "this engine has no ST 2110 outputs".to_string())
}

fn save(s: &Store) {
    let raw = {
        let mut o = s.outputs.lock();
        o.retain(|_, v| *v != OutputState::default());
        serde_json::to_string_pretty(&*o)
    };
    match raw {
        Ok(raw) => {
            if let Err(e) = crate::ui::state::write_atomic(&s.path, raw.as_bytes()) {
                tracing::error!(path = %s.path.display(), error = %e, "save ST 2110 outputs failed");
            }
        }
        Err(e) => tracing::error!(error = %e, "serialize ST 2110 outputs failed"),
    }
}

/// Set what sender device `device` plays out; `None` = the configured source.
pub fn set_source(device: u32, source: Option<String>) -> Result<(), String> {
    let s = store()?;
    let source = source.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    if let Some(v) = &source {
        roc_st2110::check_source(v)?;
    }
    if !s.node.sender_outputs().iter().any(|o| o.device == device) {
        return Err(format!("no sender device {device}"));
    }
    s.node.set_sender_source(device, source.clone());
    s.outputs.lock().entry(device).or_default().source = source;
    save(s);
    Ok(())
}

/// Set the video format of sender device `device`; `None` = the configured one.
pub fn set_format(device: u32, format: Option<&str>) -> Result<Option<String>, String> {
    let s = store()?;
    let mode = match format.map(str::trim) {
        None | Some("") => None,
        Some(f) => {
            Some(VideoMode::parse(f).ok_or_else(|| format!("unknown format `{f}` (e.g. 1080i50, 1080p50)"))?)
        }
    };
    roc_st2110::set_sender_format(device, mode);
    let name = mode.map(|m| m.name());
    s.outputs.lock().entry(device).or_default().format = name.clone();
    save(s);
    Ok(name)
}

/// Delay sender `device`'s picture and sound by `ms` (input sources; 0 = off).
pub fn set_delay(device: u32, ms: u64) -> Result<u64, String> {
    let s = store()?;
    if ms > roc_st2110::delay::MAX_DELAY_MS {
        return Err(format!("delay is at most {} s", roc_st2110::delay::MAX_DELAY_MS / 1000));
    }
    if !s.node.sender_outputs().iter().any(|o| o.device == device) {
        return Err(format!("no sender device {device}"));
    }
    roc_st2110::delay::set_sender_delay(device, ms);
    s.outputs.lock().entry(device).or_default().delay_ms = (ms > 0).then_some(ms);
    save(s);
    Ok(ms)
}

/// Remember sender `device`'s playlist (`None` = stopped).
pub fn set_playlist(device: u32, playlist: Option<Playlist>) {
    let Ok(s) = store() else { return };
    {
        let mut o = s.outputs.lock();
        let e = o.entry(device).or_default();
        if e.playlist == playlist {
            return;
        }
        e.playlist = playlist;
    }
    save(s);
}

/// Restore the saved playlists (the players start them when they run).
#[cfg(feature = "gst")]
pub fn restore_playback(media: &crate::ui::playout_media::MediaStore) {
    let Ok(s) = store() else { return };
    let saved: Vec<(u32, Playlist)> =
        s.outputs.lock().iter().filter_map(|(d, o)| Some((*d, o.playlist.clone()?))).collect();
    for (dev, p) in saved {
        let items: Vec<roc_st2110::playback::Item> = p
            .media
            .iter()
            .filter_map(|id| {
                let m = media.get(id)?;
                Some(roc_st2110::playback::Item { id: m.id.clone(), name: m.name.clone(), path: media.path_for(id)? })
            })
            .collect();
        if items.len() != p.media.len() {
            tracing::warn!(device = dev, "ST 2110 playlist: some files are no longer in the library");
        }
        tracing::info!(device = dev, items = items.len(), "ST 2110 playlist restored");
        roc_st2110::playback::restore(dev, items, p.index, p.looping, p.paused);
    }
}

/// The sender devices, their sources and formats, and the channels' inputs.
pub fn outputs_json(orch: &Orchestrator) -> Value {
    let Ok(s) = store() else {
        return json!({ "outputs": [], "channels": [] });
    };
    let saved = s.outputs.lock().clone();
    let outputs: Vec<Value> = s
        .node
        .sender_outputs()
        .into_iter()
        .map(|o| {
            let ui = saved.get(&o.device).cloned().unwrap_or_default();
            #[cfg(feature = "gst")]
            let playback = roc_st2110::playback::status(o.device);
            #[cfg(not(feature = "gst"))]
            let playback: Option<()> = None;
            json!({
                "device": o.device,
                "label": o.label,
                "source": o.source,
                "configured_source": o.configured_source,
                "video_format": o.video_format,
                "format_override": ui.format,
                "delay_ms": roc_st2110::delay::sender_delay(o.device),
                "delay": roc_st2110::delay::status(o.device),
                "audio_channels": o.audio_channels,
                "enabled": o.enabled,
                "video_legs": o.video_legs,
                "playback": playback,
            })
        })
        .collect();
    let channels: Vec<Value> = orch
        .channel_configs()
        .into_iter()
        .map(|c| {
            json!({
                "id": c.id,
                "name": c.name,
                "device": c.device,
                "input": roc_pipelines::st2110_input_number(&c.device),
                "srt_preset": c.srt_preset,
            })
        })
        .collect();
    json!({ "outputs": outputs, "channels": channels, "inputs": s.node.video_inputs() })
}

/// Input `n`: what its receivers get (transport file, legs).
pub fn input_json(n: u32) -> Result<Value, String> {
    let s = store()?;
    let receivers = s.node.receiver_transport(n);
    if receivers.is_empty() {
        return Err(format!("there is no ST 2110 input {n}"));
    }
    Ok(json!({ "device": n, "receivers": receivers }))
}

/// Output `device`: its senders' legs (active and staged) and SDPs.
pub fn output_transport_json(device: u32) -> Result<Value, String> {
    let s = store()?;
    let senders = s.node.sender_transport(device);
    if senders.is_empty() {
        return Err(format!("no sender device {device}"));
    }
    Ok(json!({ "device": device, "senders": senders }))
}

/// A change to one sender's destinations, from the UI.
#[derive(Debug, Deserialize)]
pub struct TransportEdit {
    /// `video` or `audio`.
    pub format: String,
    #[serde(default)]
    pub master_enable: Option<bool>,
    /// Per leg (red, blue); missing fields stay as they are.
    #[serde(default)]
    pub legs: Vec<LegEdit>,
}

#[derive(Debug, Default, Deserialize)]
pub struct LegEdit {
    /// Multicast group, or `auto` for the configured default.
    #[serde(default)]
    pub destination_ip: Option<String>,
    #[serde(default)]
    pub destination_port: Option<u16>,
    #[serde(default)]
    pub rtp_enabled: Option<bool>,
}

/// Apply `edit` to output `device` through IS-05 (stage + activate now),
/// the same path a controller uses.
pub fn set_output_transport(device: u32, edit: TransportEdit) -> Result<Value, String> {
    let s = store()?;
    let format = match edit.format.as_str() {
        "video" => roc_nmos::Format::Video,
        "audio" => roc_nmos::Format::Audio,
        f => return Err(format!("format must be video or audio, not `{f}`")),
    };
    let legs: Vec<Value> = edit
        .legs
        .iter()
        .map(|l| {
            let mut m = serde_json::Map::new();
            if let Some(ip) = &l.destination_ip {
                m.insert("destination_ip".into(), json!(ip.trim()));
            }
            if let Some(p) = l.destination_port {
                m.insert("destination_port".into(), json!(p));
            }
            if let Some(e) = l.rtp_enabled {
                m.insert("rtp_enabled".into(), json!(e));
            }
            Value::Object(m)
        })
        .collect();
    let mut body = json!({ "activation": { "mode": "activate_immediate" } });
    if !legs.is_empty() {
        body["transport_params"] = json!(legs);
    }
    if let Some(e) = edit.master_enable {
        body["master_enable"] = json!(e);
    }
    s.node.patch_sender_of(device, format, &body)?;
    tracing::info!(device, format = %edit.format, "ST 2110 output transport set from the UI");
    output_transport_json(device)
}

/// Device name of ST 2110 input `n` (what the capture graph reads).
fn input_device(n: u32) -> String {
    format!("ST 2110 ({n})")
}

fn check_input(n: u32) -> Result<(), String> {
    let s = store()?;
    if s.node.video_inputs().contains(&n) {
        Ok(())
    } else {
        Err(format!("there is no ST 2110 input {n}"))
    }
}

/// Add a channel on input `input`; it starts capturing right away.
pub fn add_channel(
    orch: &Orchestrator,
    ui: &crate::ui::state::UiState,
    name: &str,
    input: u32,
) -> Result<u32, String> {
    check_input(input)?;
    let all = orch.channel_configs();
    let id = all.iter().map(|c| c.id).max().unwrap_or(0) + 1;
    // New channels take presets and mode from an existing ST 2110 channel.
    let like = all.iter().find(|c| roc_pipelines::st2110_input_number(&c.device).is_some());
    let ch = roc_config::ChannelConfig {
        id,
        name: name.trim().to_string(),
        encode_preset: like.and_then(|c| c.encode_preset.clone()),
        record_preset: like.and_then(|c| c.record_preset.clone()),
        device: input_device(input),
        connection: None,
        mode: like.and_then(|c| c.mode.clone()),
        udp_egress: None,
        srt_url: None,
        srt_preset: None,
        gpu: None,
    };
    orch.add_channel(ch).map_err(|e| format!("{e:#}"))?;
    ui.ensure_channel(id, name.trim());
    ui.persist();
    if let Err(e) = orch.start_capture(id) {
        tracing::warn!(channel = id, error = %format!("{e:#}"), "new channel: capture not started");
    }
    ui.set_encode_wanted(id, true);
    Ok(id)
}

/// Rename channel `id` and/or move it to input `input`.
pub fn update_channel(
    orch: &Orchestrator,
    ui: &crate::ui::state::UiState,
    id: u32,
    name: Option<String>,
    input: Option<u32>,
) -> Result<(), String> {
    if let Some(n) = input {
        check_input(n)?;
    }
    let old = orch.channel_config(id).map_err(|e| format!("{e:#}"))?;
    let ch = orch
        .update_channel(id, name, input.map(input_device))
        .map_err(|e| format!("{e:#}"))?;
    // The recording name follows the channel name unless it was changed.
    if ch.name != old.name && ui.rec_meta(id).name == old.name {
        ui.set_rec_name(id, ch.name.clone());
    }
    Ok(())
}

pub fn remove_channel(orch: &Orchestrator, ui: &crate::ui::state::UiState, id: u32) -> Result<(), String> {
    orch.remove_channel(id).map_err(|e| format!("{e:#}"))?;
    ui.forget_channel(id);
    Ok(())
}
