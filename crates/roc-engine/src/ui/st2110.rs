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

/// The graph view's layout (node positions, nodes placed but not yet wired),
/// shared by every browser. Opaque to the engine: a JSON object, size-capped.
static LAYOUT: OnceLock<(PathBuf, Mutex<Value>)> = OnceLock::new();
const MAX_LAYOUT_BYTES: usize = 256 * 1024;

/// Modules (MXL sources, …) are kept in `modules.json`: a list of
/// `{id, kind, config}`, started again at load.
static MODULES_PATH: OnceLock<PathBuf> = OnceLock::new();
/// Held while the module list is changed and saved.
static MODULES_LOCK: Mutex<()> = parking_lot::const_mutex(());

#[derive(Debug, Serialize, Deserialize)]
struct SavedModule {
    id: String,
    kind: String,
    #[serde(default)]
    config: Value,
}

fn load_modules(data_dir: &Path) {
    let path = data_dir.join("modules.json");
    let saved: Vec<SavedModule> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for m in saved {
        if roc_st2110::module::exists(&m.id) {
            continue;
        }
        if let Err(e) = roc_st2110::module::create(Some(&m.id), &m.kind, m.config) {
            tracing::warn!(module = %m.id, kind = %m.kind, error = %e, "saved module not started");
        }
    }
    let _ = MODULES_PATH.set(path);
}

fn save_modules() -> Result<(), String> {
    let path = MODULES_PATH.get().ok_or("modules are not available")?;
    let list: Vec<SavedModule> = roc_st2110::module::specs()
        .into_iter()
        .map(|(id, kind, config)| SavedModule { id, kind, config })
        .collect();
    let raw = serde_json::to_string_pretty(&list).map_err(|e| e.to_string())?;
    crate::ui::state::write_atomic(path, raw.as_bytes()).map_err(|e| format!("save modules: {e}"))
}

/// Module kinds this build has, and the running modules with their status.
pub fn modules_json() -> Value {
    json!({ "kinds": roc_st2110::module::kinds(), "modules": roc_st2110::module::list() })
}

/// Start a module and keep it. Returns its id.
pub fn add_module(id: Option<&str>, kind: &str, config: Value) -> Result<String, String> {
    let _g = MODULES_LOCK.lock();
    let id = roc_st2110::module::create(id, kind, config)?;
    save_modules()?;
    Ok(id)
}

/// Keep player module `id`'s playlist in its config (so it plays on after a
/// restart).
#[cfg(feature = "gst")]
pub fn keep_player_playlist(id: &str) -> Result<(), String> {
    let _g = MODULES_LOCK.lock();
    let (kind, mut config) = roc_st2110::module::spec(id).ok_or_else(|| format!("no module `{id}`"))?;
    if kind != "player" {
        return Err(format!("`{id}` is not a player"));
    }
    let playlist = roc_st2110::playback::module_playlist(id);
    if config["playlist"] == playlist {
        return Ok(());
    }
    config["playlist"] = playlist;
    roc_st2110::module::store_config(id, config)?;
    save_modules()
}

/// Reconfigure module `id`.
pub fn update_module(id: &str, config: Value) -> Result<(), String> {
    let _g = MODULES_LOCK.lock();
    roc_st2110::module::update(id, config)?;
    save_modules()
}

/// Remove module `id`, unless an output plays it.
pub fn remove_module(id: &str) -> Result<(), String> {
    let _g = MODULES_LOCK.lock();
    if let Ok(s) = store() {
        let source = format!("module:{id}");
        let users: Vec<String> = s
            .node
            .sender_outputs()
            .into_iter()
            .filter(|o| o.source.trim() == source)
            .map(|o| format!("TX {}", o.device))
            .collect();
        if !users.is_empty() {
            return Err(format!("{} plays this module: give it another source first", users.join(", ")));
        }
    }
    roc_st2110::module::remove(id)?;
    save_modules()
}

/// Every flow in the MXL domain.
pub fn mxl_flows_json() -> Result<Value, String> {
    let mut v = roc_st2110::mxl_flows()?;
    // Which modules read each flow.
    let modules = roc_st2110::module::specs();
    if let Some(flows) = v["flows"].as_array_mut() {
        for f in flows {
            let id = f["id"].as_str().unwrap_or_default().to_string();
            let used: Vec<&str> = modules
                .iter()
                .filter(|(_, kind, c)| kind == "mxl-source" && (c["video"] == id.as_str() || c["audio"] == id.as_str()))
                .map(|(m, _, _)| m.as_str())
                .collect();
            f["modules"] = json!(used);
        }
    }
    Ok(v)
}

/// Load the saved outputs and apply their sources and formats.
pub fn init(node: Arc<NmosNode>, data_dir: &Path) {
    load_modules(data_dir);
    let layout_path = data_dir.join("graph-layout.json");
    let layout = std::fs::read_to_string(&layout_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let _ = LAYOUT.set((layout_path, Mutex::new(layout)));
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
        if let Some(id) = v.strip_prefix("module:").map(str::trim) {
            if !roc_st2110::module::exists(id) {
                return Err(format!("no module `{id}`"));
            }
        }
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

/// The saved graph layout (`{}` if none).
pub fn graph_layout() -> Value {
    LAYOUT.get().map(|(_, v)| v.lock().clone()).unwrap_or_else(|| json!({}))
}

/// Replace the graph layout and save it.
pub fn set_graph_layout(v: Value) -> Result<Value, String> {
    let (path, cur) = LAYOUT.get().ok_or("ST 2110 outputs not configured")?;
    if !v.is_object() {
        return Err("layout must be a JSON object".into());
    }
    let text = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
    if text.len() > MAX_LAYOUT_BYTES {
        return Err(format!("layout is larger than {} KB", MAX_LAYOUT_BYTES / 1024));
    }
    // Held across the write: concurrent saves must not share the temp file.
    let mut cur = cur.lock();
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &text).and_then(|_| std::fs::rename(&tmp, path)).map_err(|e| format!("save layout: {e}"))?;
    *cur = v.clone();
    Ok(v)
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
