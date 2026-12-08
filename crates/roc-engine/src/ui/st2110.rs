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
                "audio_channels": o.audio_channels,
                "enabled": o.enabled,
                "video_legs": o.video_legs,
                "playback": playback,
            })
        })
        .collect();
    let mut channels: Vec<Value> = orch
        .list_channel_meters()
        .into_iter()
        .map(|c| {
            json!({
                "id": c.id,
                "name": c.name,
                "input": crate::ui::tc::st2110_input(orch, c.id),
            })
        })
        .collect();
    channels.sort_by_key(|c| c["id"].as_u64());
    json!({ "outputs": outputs, "channels": channels })
}
