//! Modules: the building blocks of the node's media graph.
//!
//! A module is an instance of a kind (a test signal, a media player, an MXL
//! source, later a multiviewer, a timecode inserter, …) with a JSON config. It publishes what it produces
//! on the media bus as stream `module:ID` ([`crate::tap`]), where senders and
//! other modules subscribe. The registry creates, reconfigures and removes
//! modules at runtime; the engine keeps the list so it survives a restart.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::tap::StreamId;

/// A running module. Dropping it stops it.
pub trait Module: Send {
    /// What it is doing (counters, errors), for the API.
    fn status(&self) -> Value;
}

struct Entry {
    kind: String,
    config: Value,
    module: Box<dyn Module>,
}

static MODULES: LazyLock<Mutex<BTreeMap<String, Entry>>> = LazyLock::new(Default::default);

/// Kinds this build can create.
pub fn kinds() -> Value {
    let mut k = Vec::new();
    #[cfg(feature = "gst")]
    k.push(json!({
        "kind": "test-signal",
        "label": "Test signal",
        "description": "A test pattern with ident, text, clock and counter, and a tone on all eight channels.",
        "config": {
            "format": crate::generator::FORMATS,
            "depth": "8 or 10 (default 10)",
            "pattern": crate::gst_source::PATTERNS,
            "color": "#RRGGBB (solid-color)",
            "ident": "text at the top (default: TEST module:ID)",
            "text": "text in the middle, optional",
            "clock": "date and time, bottom left (default true)",
            "counter": "running time, bottom right (default true)",
            "tone": "default true",
            "tone_hz": "20–20000 (default 1000)",
            "tone_dbfs": "−60–0 (default −18)",
        },
        "inputs": [],
        "outputs": ["video", "audio"],
    }));
    #[cfg(feature = "gst")]
    k.push(json!({
        "kind": "player",
        "label": "Media player",
        "description": "Plays files from the media library (picture and stereo sound on channels 1–2).",
        "config": { "format": crate::generator::FORMATS, "depth": "8 or 10 (default 10)", "playlist": "kept by the engine" },
        "inputs": [],
        "outputs": ["video", "audio"],
    }));
    k.push(json!({
        "kind": "converter",
        "label": "Converter",
        "description": "Cross-converts a stream to one format: de-interlaces (1080i50 → 1080p50), interlaces (1080p50 → 1080i50) and scales (720p50 → 1080p50). Audio passes through.",
        "config": {
            "source": "in:N or module:ID",
            "format": crate::convert::FORMATS,
            "depth": "8 or 10 (default 10)",
            "deinterlace": crate::convert::DEINTERLACE,
            "audio_delay_ms": "0–1000 (default: what the conversion adds)",
        },
        "inputs": ["stream"],
        "outputs": ["video", "audio"],
    }));
    #[cfg(feature = "mxl")]
    k.push(json!({
        "kind": "mxl-source",
        "label": "MXL source",
        "description": "Reads an MXL video flow and/or audio flow from the shared-memory domain.",
        "config": { "video": "flow id (video/v210), optional", "audio": "flow id (audio/float32), optional" },
        "inputs": [],
        "outputs": ["video", "audio"],
    }));
    #[cfg(feature = "mxl")]
    k.push(json!({
        "kind": "mxl-publish",
        "label": "MXL publish",
        "description": "Publishes an input or what an output sends as MXL flows in the shared-memory domain.",
        "config": { "stream": "in:N (an input) or out:N (what an output sends)" },
        "inputs": ["stream"],
        "outputs": [],
    }));
    #[cfg(feature = "mxl")]
    k.push(json!({
        "kind": "mxl-send",
        "label": "MXL send",
        "description": "Sends a stream published to MXL to another host over MXL fabrics (into a roc-mxl-receiver there), following its format.",
        "config": {
            "stream": "in:N or out:N (published to MXL)",
            "receiver": "host:port of the receiver's control port",
            "node": "local fabric address (the IP on the link), optional",
            "provider": crate::mxl_send::PROVIDERS,
            "video": "default true",
            "audio": "default true",
        },
        "inputs": ["stream"],
        "outputs": [],
    }));
    Value::Array(k)
}

/// Module ids: 1–32 of `A-Z a-z 0-9 - _`.
pub fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn start(id: &str, kind: &str, config: &Value) -> Result<Box<dyn Module>, String> {
    let stream = StreamId::Module(id.to_string());
    match kind {
        #[cfg(feature = "gst")]
        "test-signal" => crate::generator::TestSignal::start(stream, config).map(|m| Box::new(m) as Box<dyn Module>),
        #[cfg(feature = "gst")]
        "player" => crate::playback::PlayerModule::start(id, config).map(|m| Box::new(m) as Box<dyn Module>),
        "converter" => crate::convert::Converter::start(id, config).map(|m| Box::new(m) as Box<dyn Module>),
        #[cfg(feature = "mxl")]
        "mxl-source" => crate::mxl_in::MxlSource::start(stream, config).map(|m| Box::new(m) as Box<dyn Module>),
        #[cfg(feature = "mxl")]
        "mxl-publish" => crate::mxl_out::MxlPublish::start(id, config).map(|m| Box::new(m) as Box<dyn Module>),
        #[cfg(feature = "mxl")]
        "mxl-send" => crate::mxl_send::MxlSend::start(config).map(|m| Box::new(m) as Box<dyn Module>),
        _ => {
            let _ = (&stream, config);
            Err(format!("unknown module kind `{kind}` (this build has: {})", kind_names().join(", ")))
        }
    }
}

fn kind_names() -> Vec<String> {
    kinds()
        .as_array()
        .map(|a| a.iter().filter_map(|k| k["kind"].as_str().map(String::from)).collect())
        .unwrap_or_default()
}

/// Check a config without starting anything.
pub fn check(kind: &str, config: &Value) -> Result<(), String> {
    match kind {
        #[cfg(feature = "gst")]
        "test-signal" => crate::generator::TestSignal::check(config),
        #[cfg(feature = "gst")]
        "player" => crate::playback::PlayerModule::check(config),
        "converter" => crate::convert::Converter::check(config),
        #[cfg(feature = "mxl")]
        "mxl-source" => crate::mxl_in::MxlSource::check(config),
        #[cfg(feature = "mxl")]
        "mxl-publish" => crate::mxl_out::MxlPublish::check(config),
        #[cfg(feature = "mxl")]
        "mxl-send" => crate::mxl_send::MxlSend::check(config),
        _ => {
            let _ = config;
            Err(format!("unknown module kind `{kind}`"))
        }
    }
}

/// Create module `id` (a fresh one if `None`) of `kind`. Returns its id.
pub fn create(id: Option<&str>, kind: &str, config: Value) -> Result<String, String> {
    check(kind, &config)?;
    let mut all = MODULES.lock();
    let id = match id {
        Some(id) if !valid_id(id) => return Err(format!("bad module id `{id}`")),
        Some(id) if all.contains_key(id) => return Err(format!("module `{id}` exists")),
        Some(id) => id.to_string(),
        None => fresh_id(&all, kind),
    };
    let module = start(&id, kind, &config)?;
    tracing::info!(module = %id, kind, "module started");
    all.insert(id.clone(), Entry { kind: kind.to_string(), config, module });
    Ok(id)
}

fn fresh_id(all: &BTreeMap<String, Entry>, kind: &str) -> String {
    let prefix: String = match kind {
        // Initials would clash with mxl-source's.
        "mxl-send" => "send".into(),
        _ => kind.split('-').filter_map(|w| w.chars().next()).collect(),
    };
    (1..).map(|n| format!("{prefix}{n}")).find(|id| !all.contains_key(id)).expect("unbounded")
}

/// Replace module `id`'s config (restarts it; its stream keeps its id, so
/// subscribers carry on).
pub fn update(id: &str, config: Value) -> Result<(), String> {
    let mut all = MODULES.lock();
    let e = all.get_mut(id).ok_or_else(|| format!("no module `{id}`"))?;
    check(&e.kind, &config)?;
    let kind = e.kind.clone();
    // Stop the old one first: it may hold resources the new one opens.
    let old = std::mem::replace(&mut e.module, Box::new(Stopped));
    drop(old);
    e.module = start(id, &kind, &config)?;
    e.config = config;
    tracing::info!(module = %id, kind, "module reconfigured");
    Ok(())
}

/// Keep `config` as module `id`'s config without restarting it: for state
/// the module changed itself (a player's playlist), so a restart restores it.
pub fn store_config(id: &str, config: Value) -> Result<(), String> {
    let mut all = MODULES.lock();
    let e = all.get_mut(id).ok_or_else(|| format!("no module `{id}`"))?;
    check(&e.kind, &config)?;
    e.config = config;
    Ok(())
}

/// Kind and config of module `id`.
pub fn spec(id: &str) -> Option<(String, Value)> {
    MODULES.lock().get(id).map(|e| (e.kind.clone(), e.config.clone()))
}

/// Stop and remove module `id`.
pub fn remove(id: &str) -> Result<(), String> {
    let e = MODULES.lock().remove(id).ok_or_else(|| format!("no module `{id}`"))?;
    drop(e.module);
    crate::tap::forget(&StreamId::Module(id.to_string()));
    tracing::info!(module = %id, kind = %e.kind, "module removed");
    Ok(())
}

pub fn exists(id: &str) -> bool {
    MODULES.lock().contains_key(id)
}

/// `(id, kind, config)` of every module (what the engine saves).
pub fn specs() -> Vec<(String, String, Value)> {
    MODULES.lock().iter().map(|(id, e)| (id.clone(), e.kind.clone(), e.config.clone())).collect()
}

/// Every module with its stream and status.
pub fn list() -> Value {
    let all = MODULES.lock();
    Value::Array(
        all.iter()
            .map(|(id, e)| {
                let stream = StreamId::Module(id.clone());
                json!({
                    "id": id,
                    "kind": e.kind,
                    "config": e.config,
                    "stream": stream.to_string(),
                    "video_format": crate::tap::stream_format(&stream).map(|f| f.describe()),
                    "status": e.module.status(),
                })
            })
            .collect(),
    )
}

/// Placeholder while a module restarts.
struct Stopped;

impl Module for Stopped {
    fn status(&self) -> Value {
        json!({ "state": "stopped" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_checked() {
        assert!(valid_id("ms1") && valid_id("cam-a_2"));
        assert!(!valid_id("") && !valid_id("a b") && !valid_id(&"x".repeat(33)));
    }

    #[test]
    fn unknown_kind_is_refused() {
        assert!(create(None, "no-such-kind", json!({})).is_err());
    }
}
