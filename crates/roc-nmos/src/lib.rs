//! AMWA NMOS node for ST 2110 receivers: IS-04 Node API (v1.2, v1.3) and
//! IS-05 Connection API (v1.0, v1.1), peer-to-peer (no registry).
//!
//! It presents itself the way a Blackmagic DeckLink IP 100G does (one node,
//! N devices, video/audio/data receivers, two legs) so the facility
//! controller (TFC) routes to this engine like the cards it already knows.
//! Senders are not exposed yet.

mod clock;
mod is05;
mod model;
pub mod sdp;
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
    let node = Arc::new(NmosNode { model, clock, store: Mutex::new(store), state_file, changes });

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
            let svc = tower::ServiceExt::<axum::extract::Request>::into_make_service(app);
            if let Err(e) = axum::serve(listener, svc).await {
                tracing::error!(%addr, error = %e, "NMOS listener stopped");
            }
        });
        tracing::info!(%addr, node_id = %node.model.node_id, label = %node.model.label,
            devices = node.model.devices.len(), "NMOS node API listening");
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
        .route("/x-nmos/node/{v}/sources", get(empty_node_list))
        .route("/x-nmos/node/{v}/sources/{id}", get(no_node_resource))
        .route("/x-nmos/node/{v}/flows", get(empty_node_list))
        .route("/x-nmos/node/{v}/flows/{id}", get(no_node_resource))
        .route("/x-nmos/node/{v}/senders", get(empty_node_list))
        .route("/x-nmos/node/{v}/senders/{id}", get(no_node_resource))
        // ---- IS-05 Connection API ----
        .route("/x-nmos/connection", get(|| async { dirs(CONN_VERSIONS) }))
        .route("/x-nmos/connection/{v}", get(conn_root))
        .route("/x-nmos/connection/{v}/single", get(conn_single))
        .route("/x-nmos/connection/{v}/single/senders", get(conn_empty))
        .route("/x-nmos/connection/{v}/single/senders/{id}", get(conn_no_sender))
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

async fn empty_node_list(AxPath(v): AxPath<String>) -> R {
    check(&v, NODE_VERSIONS)?;
    Ok(Json(json!([])).into_response())
}

async fn no_node_resource(AxPath((v, _id)): AxPath<(String, String)>) -> R {
    check(&v, NODE_VERSIONS)?;
    Err(not_found("resource"))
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

async fn conn_empty(AxPath(v): AxPath<String>) -> R {
    check(&v, CONN_VERSIONS)?;
    Ok(Json(json!([])).into_response())
}

async fn conn_no_sender(AxPath((v, _id)): AxPath<(String, String)>) -> R {
    check(&v, CONN_VERSIONS)?;
    Err(not_found("sender"))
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

async fn bulk_senders(AxPath(v): AxPath<String>, body: Result<Json<Value>, JsonRejection>) -> R {
    check(&v, CONN_VERSIONS)?;
    let Json(body) = body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let results: Vec<Value> = body
        .as_array()
        .map(|a| {
            a.iter()
                .map(|item| json!({"id": item.get("id"), "code": 404, "error": "sender not found"}))
                .collect()
        })
        .unwrap_or_default();
    Ok(Json(results).into_response())
}

async fn method_not_allowed() -> ApiError {
    ApiError(StatusCode::METHOD_NOT_ALLOWED, "use POST".into())
}
