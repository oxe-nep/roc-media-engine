//! AMWA NMOS node for ST 2110: IS-04 Node API (v1.2, v1.3) and IS-05
//! Connection API (v1.0, v1.1), peer-to-peer (no registry).
//!
//! It presents itself the way a Blackmagic DeckLink IP 100G does (one node,
//! N devices, video/audio/data receivers, two legs) so the facility
//! controller (TFC) routes to this engine like the cards it already knows.
//! Devices listed in `nmos.senders` also get a video and an audio sender.

mod clock;
mod is05;
mod model;
pub mod sdp;
pub mod senders;
mod tai;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::watch;
use tower::Layer;
use tower_http::cors::CorsLayer;
use tower_http::normalize_path::NormalizePathLayer;

use roc_config::NmosConfig;

pub use is05::{Activation, LegParams, ReceiverConn, TransportFile};
pub use model::Format;

const NODE_VERSIONS: &[&str] = &["v1.2", "v1.3"];
const CONN_VERSIONS: &[&str] = &["v1.0", "v1.1"];

/// A sender's active IS-05 state, for the engine's ST 2110 output side.
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveSender {
    pub sender_id: String,
    /// Device number, 1-based.
    pub device: u32,
    pub format: Format,
    pub cfg: roc_config::NmosSender,
    pub master_enable: bool,
    /// Per leg (red, blue): (source IP, group, source port, destination port), `None` = off.
    pub legs: Vec<Option<(std::net::Ipv4Addr, std::net::Ipv4Addr, u16, u16)>>,
    /// What is being sent (the transport file).
    pub sdp: String,
    /// RTP SSRC (stable per sender).
    pub ssrc: u32,
}

/// A receiver's active IS-05 state, for the engine's ST 2110 input side.
#[derive(Clone, Debug)]
pub struct ActiveReceiver {
    pub receiver_id: String,
    /// Device number, 1-based (`DeckLink IP 100G (N)`).
    pub device: u32,
    pub format: Format,
    pub conn: ReceiverConn,
}

pub struct NmosNode {
    model: model::Model,
    clock: Arc<Mutex<clock::ClockState>>,
    store: Mutex<is05::Store>,
    state_file: PathBuf,
    changes: watch::Sender<u64>,
    ptp_domain: u8,
    /// Current video mode (and its flow version) per sender device.
    video_modes: Mutex<std::collections::HashMap<u32, (senders::VideoMode, String)>>,
    /// Source set at runtime per sender device (overrides the config's `source`).
    sources: Mutex<std::collections::HashMap<u32, String>>,
}

/// One sender device as the UI shows it.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SenderOutput {
    pub device: u32,
    pub label: String,
    /// Source from the config.
    pub configured_source: String,
    /// Source in use (configured or set at runtime).
    pub source: String,
    /// Current video mode, e.g. `1080i50`.
    pub video_format: String,
    pub audio_channels: u16,
    /// A controller (or the config) enabled the video sender.
    pub enabled: bool,
    /// Destinations of the video sender, per leg (`group:port`), when enabled.
    pub video_legs: Vec<Option<String>>,
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(json!({"code": self.0.as_u16(), "error": self.1, "debug": null})),
        )
            .into_response()
    }
}

fn not_found(what: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, format!("{what} not found"))
}

fn check(v: &str, versions: &[&str]) -> Result<(), ApiError> {
    if versions.contains(&v) {
        Ok(())
    } else {
        Err(ApiError(StatusCode::NOT_FOUND, format!("API version {v} not supported")))
    }
}

fn dirs(items: &[&str]) -> Json<Value> {
    Json(json!(items.iter().map(|s| format!("{s}/")).collect::<Vec<_>>()))
}

/// Build the node, restore saved IS-05 state, start the clock poller and
/// one HTTP listener per `bind` address. Listener failures are logged, not fatal.
pub async fn start(cfg: NmosConfig, data_dir: &Path) -> Result<Arc<NmosNode>> {
    anyhow::ensure!(!cfg.interfaces.is_empty(), "nmos.interfaces is empty");
    let seed = cfg.id_seed.clone().unwrap_or_else(|| {
        std::fs::read_to_string("/etc/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "roc-media-engine".into())
    });
    let model = model::Model::build(&cfg, &seed, tai::now_str());
    let state_file = if cfg.state_file.is_absolute() {
        cfg.state_file.clone()
    } else {
        data_dir.join(&cfg.state_file)
    };
    let mut store = is05::Store::new(&model);
    match store.load(&state_file) {
        Ok(n) if n > 0 => tracing::info!(restored = n, file = %state_file.display(), "NMOS IS-05 state restored"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %format!("{e:#}"), file = %state_file.display(), "NMOS state file unreadable — starting clean"),
    }
    let clock = Arc::new(Mutex::new(clock::ClockState::default()));
    clock::spawn_poll(cfg.ptp_uds.clone(), cfg.ptp_domain, clock.clone());

    let (changes, _) = watch::channel(0u64);
    let ptp_domain = cfg.ptp_domain;
    let node = Arc::new(NmosNode {
        model,
        clock,
        store: Mutex::new(store),
        state_file,
        changes,
        ptp_domain,
        video_modes: Mutex::new(Default::default()),
        sources: Mutex::new(Default::default()),
    });

    for b in &cfg.bind {
        let addr: SocketAddr = b.parse().with_context(|| format!("nmos.bind `{b}`"))?;
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => {
                tracing::error!(%addr, error = %e, "NMOS listener bind failed");
                continue;
            }
        };
        let app = NormalizePathLayer::trim_trailing_slash().layer(router(node.clone()));
        tokio::spawn(async move {
            let svc = axum::ServiceExt::<axum::extract::Request>::into_make_service(app);
            if let Err(e) = axum::serve(listener, svc).await {
                tracing::error!(%addr, error = %e, "NMOS listener stopped");
            }
        });
        tracing::info!(%addr, node_id = %node.model.node_id, label = %node.model.label,
            devices = node.model.devices.len(), senders = node.model.senders.len(), "NMOS node API listening");
    }
    Ok(node)
}

impl NmosNode {
    pub fn node_id(&self) -> &str {
        &self.model.node_id
    }

    /// Bumped on every activation; `changed()` it to react to routing.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub fn active_receivers(&self) -> Vec<ActiveReceiver> {
        let store = self.store.lock();
        store
            .receivers
            .iter()
            .map(|(id, r)| ActiveReceiver {
                receiver_id: id.clone(),
                device: r.device,
                format: r.format,
                conn: r.active.clone(),
            })
            .collect()
    }

    pub fn active_senders(&self) -> Vec<ActiveSender> {
        let store = self.store.lock();
        self.model
            .senders
            .iter()
            .filter_map(|d| {
                let st = store.senders.get(&d.id)?;
                Some(ActiveSender {
                    sender_id: d.id.clone(),
                    device: d.device_index,
                    format: d.format,
                    cfg: self.live_cfg(d),
                    master_enable: st.active.master_enable,
                    legs: (0..st.active.transport_params.len()).map(|i| st.active.leg(i)).collect(),
                    sdp: self.sender_sdp(&self.live_def(d), st),
                    ssrc: senders::id_hash(&d.id),
                })
            })
            .collect()
    }

    fn sender_sdp(&self, d: &senders::SenderDef, st: &is05::SendState) -> String {
        let (gmid, traceable) = {
            let c = self.clock.lock();
            (c.gmid.clone(), c.locked && c.traceable)
        };
        senders::sdp(d, &st.active, &st.version, gmid.as_deref(), traceable, self.ptp_domain)
    }

    fn live_cfg(&self, d: &senders::SenderDef) -> roc_config::NmosSender {
        let mut cfg = d.cfg.clone();
        if let Some(s) = self.sources.lock().get(&d.device_index) {
            cfg.source = s.clone();
        }
        cfg
    }

    /// Set what sender device `device` plays out (video and audio); `None` =
    /// back to the configured source. A running sender restarts with it.
    /// Returns true when it changed.
    pub fn set_sender_source(&self, device: u32, source: Option<String>) -> bool {
        let changed = {
            let mut m = self.sources.lock();
            match source {
                Some(s) => m.insert(device, s.clone()).as_ref() != Some(&s),
                None => m.remove(&device).is_some(),
            }
        };
        if changed {
            tracing::info!(device, "NMOS sender source changed");
            self.changes.send_modify(|n| *n += 1);
        }
        changed
    }

    /// Device `device`'s receivers as IS-05 sees them: what each receives
    /// (the transport file) and on which legs.
    pub fn receiver_transport(&self, device: u32) -> Vec<Value> {
        let store = self.store.lock();
        store
            .receivers
            .iter()
            .filter(|(_, r)| r.device == device)
            .map(|(id, r)| {
                json!({
                    "receiver_id": id,
                    "format": r.format,
                    "master_enable": r.active.master_enable,
                    "sender_id": r.active.sender_id,
                    "sdp": r.active.transport_file.data,
                    "legs": r.active.transport_params,
                })
            })
            .collect()
    }

    /// Device `device`'s senders: active legs, what is staged, and the SDP.
    pub fn sender_transport(&self, device: u32) -> Vec<Value> {
        let store = self.store.lock();
        self.model
            .senders
            .iter()
            .filter(|d| d.device_index == device)
            .filter_map(|d| {
                let st = store.senders.get(&d.id)?;
                Some(json!({
                    "sender_id": d.id,
                    "format": d.format,
                    "label": d.label,
                    "master_enable": st.active.master_enable,
                    "receiver_id": st.active.receiver_id,
                    "legs": st.active.transport_params,
                    "staged_legs": st.staged.transport_params,
                    "sdp": self.sender_sdp(&self.live_def(d), st),
                }))
            })
            .collect()
    }

    /// IS-05 PATCH of device `device`'s `format` sender, exactly as a
    /// controller would send it (`body` is a staged-parameters object). The
    /// UI uses it to set destinations; a controller may change them again.
    pub fn patch_sender_of(self: &Arc<Self>, device: u32, format: Format, body: &Value) -> Result<Value, String> {
        let id = self
            .model
            .senders
            .iter()
            .find(|d| d.device_index == device && d.format == format)
            .map(|d| d.id.clone())
            .ok_or_else(|| format!("device {device} has no {} sender", format.word()))?;
        self.patch_sender(&id, body).map(|(_, v)| v).map_err(|e| e.1)
    }

    /// Device numbers that have a video receiver (the inputs a channel can use).
    pub fn video_inputs(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self
            .model
            .receivers
            .iter()
            .filter(|r| r.format == Format::Video)
            .map(|r| r.device_index)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// The sender devices (one entry per device, from its video sender).
    pub fn sender_outputs(&self) -> Vec<SenderOutput> {
        let store = self.store.lock();
        let mut out: Vec<SenderOutput> = self
            .model
            .senders
            .iter()
            .filter(|d| d.format == Format::Video)
            .map(|d| {
                let st = store.senders.get(&d.id);
                let enabled = st.is_some_and(|s| s.active.master_enable);
                let video_legs = match st {
                    Some(s) if enabled => (0..s.active.transport_params.len())
                        .map(|i| s.active.leg(i).map(|(_, g, _, p)| format!("{g}:{p}")))
                        .collect(),
                    _ => Vec::new(),
                };
                SenderOutput {
                    device: d.device_index,
                    label: d.label.clone(),
                    configured_source: d.cfg.source.clone(),
                    source: self.live_cfg(d).source,
                    video_format: self.live_def(d).video.name(),
                    audio_channels: d.cfg.audio_channels,
                    enabled,
                    video_legs,
                }
            })
            .collect();
        out.sort_by_key(|o| o.device);
        out
    }

    /// The sender as it is now (its device's current video mode).
    fn live_def(&self, d: &senders::SenderDef) -> senders::SenderDef {
        let mut d = d.clone();
        if d.format == Format::Video {
            if let Some((m, _)) = self.video_modes.lock().get(&d.device_index) {
                d.video = *m;
            }
        }
        d
    }

    /// Flow / source version: changes with the video mode.
    fn flow_version(&self, d: &senders::SenderDef) -> String {
        match self.video_modes.lock().get(&d.device_index) {
            Some((_, v)) if d.format == Format::Video => v.clone(),
            _ => self.model.version.clone(),
        }
    }

    /// Set the video mode of sender device `device` (e.g. to follow the input
    /// it plays out). Returns true when it changed: the flow, source and
    /// sender get new versions and the change is signalled like an activation.
    pub fn set_sender_video(&self, device: u32, mode: senders::VideoMode) -> bool {
        let current = self.video_modes.lock().get(&device).map(|(m, _)| *m).unwrap_or_default();
        if current == mode {
            return false;
        }
        let version = tai::now_str();
        self.video_modes.lock().insert(device, (mode, version.clone()));
        {
            let mut store = self.store.lock();
            for d in self.model.senders.iter().filter(|d| d.device_index == device && d.format == Format::Video) {
                if let Some(st) = store.senders.get_mut(&d.id) {
                    st.version = version.clone();
                }
            }
        }
        tracing::info!(device, ?mode, "NMOS sender video mode changed");
        self.changes.send_modify(|n| *n += 1);
        true
    }

    fn sender_json(&self, d: &senders::SenderDef, st: &is05::SendState) -> Value {
        json!({
            "id": d.id,
            "version": st.version,
            "label": d.label,
            "description": d.description,
            "tags": d.tags,
            "flow_id": d.flow_id,
            "transport": "urn:x-nmos:transport:rtp.mcast",
            "device_id": d.device_id,
            "manifest_href": format!("{}/x-nmos/connection/v1.1/single/senders/{}/transportfile", self.model.base_url(), d.id),
            "interface_bindings": self.model.interfaces.iter().map(|i| i.name.clone()).collect::<Vec<_>>(),
            "subscription": {"receiver_id": st.active.receiver_id, "active": st.active.master_enable},
        })
    }

    /// IS-05 PATCH /staged for a sender.
    fn patch_sender(self: &Arc<Self>, id: &str, body: &Value) -> Result<(StatusCode, Value), ApiError> {
        let legs = self.model.leg_ips();
        let def = self.model.sender(id).ok_or_else(|| not_found("sender"))?;
        let mut store = self.store.lock();
        let st = store.senders.get_mut(id).ok_or_else(|| not_found("sender"))?;
        let mut staged = st.staged.clone();
        let req = senders::apply_patch(&mut staged, body, &legs)
            .map_err(|e| ApiError(StatusCode::from_u16(e.code).unwrap_or(StatusCode::BAD_REQUEST), e.msg))?;
        let pending = is05::is_scheduled(&st.staged.activation);
        let cancels = req.as_ref().is_some_and(|a| a.mode.is_none());
        if pending && !cancels {
            return Err(ApiError(StatusCode::LOCKED, "a scheduled activation is pending; cancel it first".into()));
        }
        let (code, response) = match req {
            None => {
                st.staged = staged;
                (StatusCode::OK, serde_json::to_value(&st.staged).unwrap_or_default())
            }
            Some(a) if a.mode.is_none() => {
                staged.activation = is05::Activation::default();
                st.staged = staged;
                st.sched_gen += 1;
                (StatusCode::OK, serde_json::to_value(&st.staged).unwrap_or_default())
            }
            Some(a) if a.mode.as_deref() == Some("activate_immediate") => {
                st.staged = staged;
                let act = is05::activate_sender(st, def, &legs, "activate_immediate", None);
                let mut resp = st.staged.clone();
                resp.activation = act;
                log_sender_activation(def, st);
                self.persist(&store);
                self.notify();
                return Ok((StatusCode::OK, serde_json::to_value(&resp).unwrap_or_default()));
            }
            Some(a) => {
                let mode = a.mode.clone().unwrap_or_default();
                let req_t = a.requested_time.as_deref().and_then(tai::parse).unwrap_or((0, 0));
                let target = if mode == "activate_scheduled_relative" { tai::add(tai::now(), req_t) } else { req_t };
                staged.activation = is05::Activation {
                    mode: Some(mode.clone()),
                    requested_time: a.requested_time.clone(),
                    activation_time: Some(tai::fmt(target)),
                };
                st.staged = staged;
                st.sched_gen += 1;
                let gen = st.sched_gen;
                let (node, sid, req_s) = (self.clone(), id.to_string(), a.requested_time.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(tai::until(target)).await;
                    node.fire_scheduled_sender(&sid, gen, &mode, req_s);
                });
                (StatusCode::ACCEPTED, serde_json::to_value(&st.staged).unwrap_or_default())
            }
        };
        self.persist(&store);
        Ok((code, response))
    }

    fn fire_scheduled_sender(&self, id: &str, gen: u64, mode: &str, requested: Option<String>) {
        let legs = self.model.leg_ips();
        let Some(def) = self.model.sender(id) else { return };
        let mut store = self.store.lock();
        let Some(st) = store.senders.get_mut(id) else { return };
        if st.sched_gen != gen {
            return;
        }
        is05::activate_sender(st, def, &legs, mode, requested);
        log_sender_activation(def, st);
        self.persist(&store);
        drop(store);
        self.notify();
    }

    fn persist(&self, store: &is05::Store) {
        if let Err(e) = store.save(&self.state_file) {
            tracing::warn!(error = %format!("{e:#}"), file = %self.state_file.display(), "NMOS state save failed");
        }
    }

    fn notify(&self) {
        self.changes.send_modify(|v| *v += 1);
    }

    fn self_json(&self) -> Value {
        let m = &self.model;
        let clock = self.clock.lock().clone();
        json!({
            "id": m.node_id,
            "version": clock.changed.clone().unwrap_or_else(|| m.version.clone()),
            "label": m.label,
            "description": "",
            "tags": {},
            "href": format!("{}/", m.base_url()),
            "hostname": m.hostname,
            "api": {
                "versions": NODE_VERSIONS,
                "endpoints": [{"host": m.api_host, "port": m.api_port, "protocol": "http", "authorization": false}],
            },
            "caps": {},
            "services": [],
            "clocks": [clock.json()],
            "interfaces": m.interfaces.iter().map(|i| json!({
                "chassis_id": i.mac, "port_id": i.mac, "name": i.name,
            })).collect::<Vec<_>>(),
        })
    }

    fn receiver_json(&self, r: &model::ReceiverDef, st: &is05::RecState) -> Value {
        json!({
            "id": r.id,
            "version": st.version,
            "label": r.label,
            "description": r.description,
            "tags": r.tags,
            "device_id": r.device_id,
            "transport": "urn:x-nmos:transport:rtp.mcast",
            "interface_bindings": self.model.interfaces.iter().map(|i| i.name.clone()).collect::<Vec<_>>(),
            "subscription": {"sender_id": st.active.sender_id, "active": st.active.master_enable},
            "format": r.format.urn(),
            "caps": model::caps(r.format),
        })
    }

    /// IS-05 PATCH /staged (single or bulk).
    fn patch(self: &Arc<Self>, id: &str, body: &Value) -> Result<(StatusCode, Value), ApiError> {
        let legs = self.model.leg_ips();
        let mut store = self.store.lock();
        let rec = store.receivers.get_mut(id).ok_or_else(|| not_found("receiver"))?;

        let mut staged = rec.staged.clone();
        let req = is05::apply_patch(&mut staged, body, &legs, rec.format)
            .map_err(|e| ApiError(StatusCode::from_u16(e.code).unwrap_or(StatusCode::BAD_REQUEST), e.msg))?;

        let pending = is05::is_scheduled(&rec.staged.activation);
        let cancels = req.as_ref().is_some_and(|a| a.mode.is_none());
        if pending && !cancels {
            return Err(ApiError(StatusCode::LOCKED, "a scheduled activation is pending; cancel it first".into()));
        }

        let (code, response) = match req {
            None => {
                rec.staged = staged;
                (StatusCode::OK, serde_json::to_value(&rec.staged).unwrap_or_default())
            }
            Some(a) if a.mode.is_none() => {
                staged.activation = is05::Activation::default();
                rec.staged = staged;
                rec.sched_gen += 1;
                (StatusCode::OK, serde_json::to_value(&rec.staged).unwrap_or_default())
            }
            Some(a) if a.mode.as_deref() == Some("activate_immediate") => {
                rec.staged = staged;
                let act = is05::activate(rec, &legs, "activate_immediate", None);
                let mut resp = rec.staged.clone();
                resp.activation = act;
                log_activation(&self.model, id, rec);
                self.persist(&store);
                self.notify();
                return Ok((StatusCode::OK, serde_json::to_value(&resp).unwrap_or_default()));
            }
            Some(a) => {
                let mode = a.mode.clone().unwrap_or_default();
                let req_t = a.requested_time.as_deref().and_then(tai::parse).unwrap_or((0, 0));
                let target = if mode == "activate_scheduled_relative" { tai::add(tai::now(), req_t) } else { req_t };
                staged.activation = is05::Activation {
                    mode: Some(mode.clone()),
                    requested_time: a.requested_time.clone(),
                    activation_time: Some(tai::fmt(target)),
                };
                rec.staged = staged;
                rec.sched_gen += 1;
                let gen = rec.sched_gen;
                let (node, rid, req_s) = (self.clone(), id.to_string(), a.requested_time.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(tai::until(target)).await;
                    node.fire_scheduled(&rid, gen, &mode, req_s);
                });
                (StatusCode::ACCEPTED, serde_json::to_value(&rec.staged).unwrap_or_default())
            }
        };
        self.persist(&store);
        Ok((code, response))
    }

    fn fire_scheduled(&self, id: &str, gen: u64, mode: &str, requested: Option<String>) {
        let legs = self.model.leg_ips();
        let mut store = self.store.lock();
        let Some(rec) = store.receivers.get_mut(id) else { return };
        if rec.sched_gen != gen {
            return; // cancelled or superseded
        }
        is05::activate(rec, &legs, mode, requested);
        log_activation(&self.model, id, rec);
        self.persist(&store);
        drop(store);
        self.notify();
    }
}

fn log_sender_activation(def: &senders::SenderDef, st: &is05::SendState) {
    let legs: Vec<String> = (0..st.active.transport_params.len())
        .map(|i| match st.active.leg(i) {
            Some((src, g, sp, dp)) => format!("{src}:{sp} -> {g}:{dp}"),
            None => "(off)".into(),
        })
        .collect();
    tracing::info!(sender = %def.description, id = %def.id, enabled = st.active.master_enable, legs = ?legs, "NMOS sender activated");
}

fn log_activation(model: &model::Model, id: &str, rec: &is05::RecState) {
    let legs: Vec<String> = rec
        .active
        .transport_params
        .iter()
        .map(|l| {
            format!(
                "{}{}:{} src={} via {}",
                if l.rtp_enabled { "" } else { "(off) " },
                l.multicast_ip.as_deref().unwrap_or("-"),
                l.destination_port,
                l.source_ip.as_deref().unwrap_or("-"),
                l.interface_ip.as_str().unwrap_or("-"),
            )
        })
        .collect();
    let label = model.receiver(id).map(|r| format!("{} {}", r.label, r.format.word())).unwrap_or_default();
    tracing::info!(receiver = %label, id, enabled = rec.active.master_enable, legs = ?legs, "NMOS receiver activated");
}

fn router(node: Arc<NmosNode>) -> Router {
    Router::new()
        .route("/", get(|| async { dirs(&["x-nmos"]) }))
        .route("/x-nmos", get(|| async { dirs(&["node", "connection"]) }))
        // ---- IS-04 Node API ----
        .route("/x-nmos/node", get(|| async { dirs(NODE_VERSIONS) }))
        .route("/x-nmos/node/{v}", get(node_root))
        .route("/x-nmos/node/{v}/self", get(node_self))
        .route("/x-nmos/node/{v}/devices", get(devices))
        .route("/x-nmos/node/{v}/devices/{id}", get(device))
        .route("/x-nmos/node/{v}/receivers", get(receivers))
        .route("/x-nmos/node/{v}/receivers/{id}", get(receiver))
        .route("/x-nmos/node/{v}/receivers/{id}/target", axum::routing::put(receiver_target))
        .route("/x-nmos/node/{v}/sources", get(sources))
        .route("/x-nmos/node/{v}/sources/{id}", get(source))
        .route("/x-nmos/node/{v}/flows", get(flows))
        .route("/x-nmos/node/{v}/flows/{id}", get(flow))
        .route("/x-nmos/node/{v}/senders", get(senders_list))
        .route("/x-nmos/node/{v}/senders/{id}", get(sender))
        // ---- IS-05 Connection API ----
        .route("/x-nmos/connection", get(|| async { dirs(CONN_VERSIONS) }))
        .route("/x-nmos/connection/{v}", get(conn_root))
        .route("/x-nmos/connection/{v}/single", get(conn_single))
        .route("/x-nmos/connection/{v}/single/senders", get(conn_senders))
        .route("/x-nmos/connection/{v}/single/senders/{id}", get(conn_sender_root))
        .route("/x-nmos/connection/{v}/single/senders/{id}/constraints", get(conn_sender_constraints))
        .route("/x-nmos/connection/{v}/single/senders/{id}/staged", get(conn_sender_staged).patch(conn_sender_staged_patch))
        .route("/x-nmos/connection/{v}/single/senders/{id}/active", get(conn_sender_active))
        .route("/x-nmos/connection/{v}/single/senders/{id}/transportfile", get(conn_sender_transportfile))
        .route("/x-nmos/connection/{v}/single/senders/{id}/transporttype", get(conn_sender_transporttype))
        .route("/x-nmos/connection/{v}/single/receivers", get(conn_receivers))
        .route("/x-nmos/connection/{v}/single/receivers/{id}", get(conn_receiver_root))
        .route("/x-nmos/connection/{v}/single/receivers/{id}/constraints", get(conn_constraints))
        .route("/x-nmos/connection/{v}/single/receivers/{id}/staged", get(conn_staged).patch(conn_staged_patch))
        .route("/x-nmos/connection/{v}/single/receivers/{id}/active", get(conn_active))
        .route("/x-nmos/connection/{v}/single/receivers/{id}/transporttype", get(conn_transporttype))
        .route("/x-nmos/connection/{v}/bulk", get(conn_bulk))
        .route("/x-nmos/connection/{v}/bulk/receivers", post(bulk_receivers).get(method_not_allowed))
        .route("/x-nmos/connection/{v}/bulk/senders", post(bulk_senders).get(method_not_allowed))
        .layer(CorsLayer::permissive())
        .with_state(node)
}

type S = State<Arc<NmosNode>>;
type R = Result<Response, ApiError>;

async fn node_root(AxPath(v): AxPath<String>) -> R {
    check(&v, NODE_VERSIONS)?;
    Ok(dirs(&["self", "sources", "flows", "devices", "senders", "receivers"]).into_response())
}

async fn node_self(State(n): S, AxPath(v): AxPath<String>) -> R {
    check(&v, NODE_VERSIONS)?;
    Ok(Json(n.self_json()).into_response())
}

async fn devices(State(n): S, AxPath(v): AxPath<String>) -> R {
    check(&v, NODE_VERSIONS)?;
    Ok(Json(n.model.devices.iter().map(|d| n.model.device_json(d)).collect::<Vec<_>>()).into_response())
}

async fn device(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, NODE_VERSIONS)?;
    let d = n.model.device(&id).ok_or_else(|| not_found("device"))?;
    Ok(Json(n.model.device_json(d)).into_response())
}

async fn receivers(State(n): S, AxPath(v): AxPath<String>) -> R {
    check(&v, NODE_VERSIONS)?;
    let store = n.store.lock();
    let list: Vec<Value> = n
        .model
        .receivers
        .iter()
        .filter_map(|r| store.receivers.get(&r.id).map(|st| n.receiver_json(r, st)))
        .collect();
    Ok(Json(list).into_response())
}

async fn receiver(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, NODE_VERSIONS)?;
    let r = n.model.receiver(&id).ok_or_else(|| not_found("receiver"))?;
    let store = n.store.lock();
    let st = store.receivers.get(&id).ok_or_else(|| not_found("receiver"))?;
    Ok(Json(n.receiver_json(r, st)).into_response())
}

async fn receiver_target(AxPath((v, _id)): AxPath<(String, String)>) -> R {
    check(&v, NODE_VERSIONS)?;
    Err(ApiError(StatusCode::NOT_IMPLEMENTED, "use IS-05 to connect receivers".into()))
}

async fn senders_list(State(n): S, AxPath(v): AxPath<String>) -> R {
    check(&v, NODE_VERSIONS)?;
    let store = n.store.lock();
    let list: Vec<Value> =
        n.model.senders.iter().filter_map(|d| store.senders.get(&d.id).map(|st| n.sender_json(d, st))).collect();
    Ok(Json(list).into_response())
}

async fn sender(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, NODE_VERSIONS)?;
    let d = n.model.sender(&id).ok_or_else(|| not_found("sender"))?;
    let store = n.store.lock();
    let st = store.senders.get(&id).ok_or_else(|| not_found("sender"))?;
    Ok(Json(n.sender_json(d, st)).into_response())
}

async fn flows(State(n): S, AxPath(v): AxPath<String>) -> R {
    check(&v, NODE_VERSIONS)?;
    Ok(Json(n.model.senders.iter().map(|d| senders::flow_json(&n.live_def(d), &n.flow_version(d))).collect::<Vec<_>>()).into_response())
}

async fn flow(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, NODE_VERSIONS)?;
    let d = n.model.senders.iter().find(|d| d.flow_id == id).ok_or_else(|| not_found("flow"))?;
    Ok(Json(senders::flow_json(&n.live_def(d), &n.flow_version(d))).into_response())
}

async fn sources(State(n): S, AxPath(v): AxPath<String>) -> R {
    check(&v, NODE_VERSIONS)?;
    Ok(Json(n.model.senders.iter().map(|d| senders::source_json(&n.live_def(d), &n.flow_version(d))).collect::<Vec<_>>()).into_response())
}

async fn source(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, NODE_VERSIONS)?;
    let d = n.model.senders.iter().find(|d| d.source_id == id).ok_or_else(|| not_found("source"))?;
    Ok(Json(senders::source_json(&n.live_def(d), &n.flow_version(d))).into_response())
}

async fn conn_root(AxPath(v): AxPath<String>) -> R {
    check(&v, CONN_VERSIONS)?;
    Ok(dirs(&["bulk", "single"]).into_response())
}

async fn conn_single(AxPath(v): AxPath<String>) -> R {
    check(&v, CONN_VERSIONS)?;
    Ok(dirs(&["senders", "receivers"]).into_response())
}

async fn conn_bulk(AxPath(v): AxPath<String>) -> R {
    check(&v, CONN_VERSIONS)?;
    Ok(dirs(&["senders", "receivers"]).into_response())
}

async fn conn_senders(State(n): S, AxPath(v): AxPath<String>) -> R {
    check(&v, CONN_VERSIONS)?;
    Ok(Json(n.model.senders.iter().map(|d| format!("{}/", d.id)).collect::<Vec<_>>()).into_response())
}

async fn conn_sender_root(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    n.model.sender(&id).ok_or_else(|| not_found("sender"))?;
    let mut items = vec!["constraints", "staged", "active", "transportfile"];
    if v != "v1.0" {
        items.push("transporttype");
    }
    Ok(dirs(&items).into_response())
}

async fn conn_sender_constraints(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    n.model.sender(&id).ok_or_else(|| not_found("sender"))?;
    Ok(Json(senders::constraints_json(&n.model.leg_ips())).into_response())
}

async fn conn_sender_staged(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    let store = n.store.lock();
    let st = store.senders.get(&id).ok_or_else(|| not_found("sender"))?;
    Ok(Json(&st.staged).into_response())
}

async fn conn_sender_staged_patch(
    State(n): S,
    AxPath((v, id)): AxPath<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> R {
    check(&v, CONN_VERSIONS)?;
    let Json(body) = body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let (code, resp) = n.patch_sender(&id, &body)?;
    Ok((code, Json(resp)).into_response())
}

async fn conn_sender_active(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    let store = n.store.lock();
    let st = store.senders.get(&id).ok_or_else(|| not_found("sender"))?;
    Ok(Json(&st.active).into_response())
}

async fn conn_sender_transportfile(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    let d = n.model.sender(&id).ok_or_else(|| not_found("sender"))?;
    let store = n.store.lock();
    let st = store.senders.get(&id).ok_or_else(|| not_found("sender"))?;
    let body = n.sender_sdp(&n.live_def(d), st);
    Ok(([(axum::http::header::CONTENT_TYPE, "application/sdp")], body).into_response())
}

async fn conn_sender_transporttype(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    n.model.sender(&id).ok_or_else(|| not_found("sender"))?;
    Ok(Json(json!("urn:x-nmos:transport:rtp")).into_response())
}

async fn conn_receivers(State(n): S, AxPath(v): AxPath<String>) -> R {
    check(&v, CONN_VERSIONS)?;
    Ok(Json(n.model.receivers.iter().map(|r| format!("{}/", r.id)).collect::<Vec<_>>()).into_response())
}

async fn conn_receiver_root(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    n.model.receiver(&id).ok_or_else(|| not_found("receiver"))?;
    let mut items = vec!["constraints", "staged", "active"];
    if v != "v1.0" {
        items.push("transporttype");
    }
    Ok(dirs(&items).into_response())
}

async fn conn_constraints(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    n.model.receiver(&id).ok_or_else(|| not_found("receiver"))?;
    Ok(Json(n.model.constraints_json()).into_response())
}

async fn conn_staged(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    let store = n.store.lock();
    let st = store.receivers.get(&id).ok_or_else(|| not_found("receiver"))?;
    Ok(Json(&st.staged).into_response())
}

async fn conn_staged_patch(
    State(n): S,
    AxPath((v, id)): AxPath<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> R {
    check(&v, CONN_VERSIONS)?;
    let Json(body) = body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let (code, resp) = n.patch(&id, &body)?;
    Ok((code, Json(resp)).into_response())
}

async fn conn_active(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    let store = n.store.lock();
    let st = store.receivers.get(&id).ok_or_else(|| not_found("receiver"))?;
    Ok(Json(&st.active).into_response())
}

async fn conn_transporttype(State(n): S, AxPath((v, id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    n.model.receiver(&id).ok_or_else(|| not_found("receiver"))?;
    Ok(Json(json!("urn:x-nmos:transport:rtp")).into_response())
}

async fn bulk_receivers(State(n): S, AxPath(v): AxPath<String>, body: Result<Json<Value>, JsonRejection>) -> R {
    check(&v, CONN_VERSIONS)?;
    let Json(body) = body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let items = body.as_array().ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "body must be an array".into()))?;
    let results: Vec<Value> = items
        .iter()
        .map(|item| {
            let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
            let params = item.get("params").cloned().unwrap_or(Value::Null);
            match n.patch(id, &params) {
                Ok((code, _)) => json!({"id": id, "code": code.as_u16()}),
                Err(ApiError(code, msg)) => json!({"id": id, "code": code.as_u16(), "error": msg}),
            }
        })
        .collect();
    Ok(Json(results).into_response())
}

async fn bulk_senders(State(n): S, AxPath(v): AxPath<String>, body: Result<Json<Value>, JsonRejection>) -> R {
    check(&v, CONN_VERSIONS)?;
    let Json(body) = body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let items = body.as_array().ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "body must be an array".into()))?;
    let results: Vec<Value> = items
        .iter()
        .map(|item| {
            let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
            let params = item.get("params").cloned().unwrap_or(Value::Null);
            match n.patch_sender(id, &params) {
                Ok((code, _)) => json!({"id": id, "code": code.as_u16()}),
                Err(ApiError(code, msg)) => json!({"id": id, "code": code.as_u16(), "error": msg}),
            }
        })
        .collect();
    Ok(Json(results).into_response())
}

async fn method_not_allowed() -> ApiError {
    ApiError(StatusCode::METHOD_NOT_ALLOWED, "use POST".into())
}
