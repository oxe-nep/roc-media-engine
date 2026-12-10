use std::path::PathBuf;

use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use roc_pipelines::RecordingRole;
use tokio::io::AsyncWriteExt;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::gst_task::run_blocking;
use crate::ui::library;
use crate::ui::playout_media::MAX_MEDIA_UPLOAD_BYTES;
use crate::ui::snapshot;
use crate::ui::tc;
use crate::ui::AppState;

pub fn router() -> Router<AppState> {
    let r = Router::new();
    #[cfg(feature = "gst")]
    let r = r
        .route("/api/st2110/playback", get(st2110_playback_list))
        .route("/api/st2110/playback/{sender}", get(st2110_playback_get).post(st2110_playback_cmd))
        .route("/api/st2110/senders/{device}/format", put(st2110_sender_format))
        .route("/api/st2110/modules/{id}/player", post(st2110_module_player));
    r
        .route("/api/st2110/outputs", get(st2110_outputs))
        .route("/api/st2110/outputs/{device}/source", put(st2110_output_source))
        .route("/api/st2110/outputs/{device}/delay", put(st2110_output_delay))
        .route("/api/st2110/outputs/{device}/transport", get(st2110_output_transport).patch(st2110_output_transport_set))
        .route("/api/st2110/inputs/{device}", get(st2110_input))
        .route("/api/st2110/graph/layout", get(st2110_graph_layout).put(st2110_graph_layout_set))
        .route("/api/st2110/modules", get(st2110_modules).post(st2110_module_add))
        .route("/api/st2110/modules/{id}", put(st2110_module_update).delete(st2110_module_remove))
        .route("/api/st2110/mxl/flows", get(st2110_mxl_flows))
        .route("/api/st2110/channels", axum::routing::post(st2110_channel_add))
        .route("/api/st2110/channels/{id}", put(st2110_channel_update).delete(st2110_channel_remove))
        .route("/api/st2110/channels/{id}/srt-preset", put(st2110_channel_srt_preset))
        .route("/api/streams", get(list_streams))
        .route("/api/streams/{id}/start", post(start_stream))
        .route("/api/streams/{id}/stop", post(stop_stream))
        .route("/api/streams/{id}/logs", get(stream_logs))
        .route("/api/streams/{id}/encode-preset", put(set_stream_preset))
        .route("/api/streams/{id}/record-preset", put(set_stream_record_preset))
        .route("/api/recordings", get(list_recordings))
        .route("/api/recordings/gang", get(gang_status))
        .route("/api/recordings/gang/start", post(gang_start))
        .route("/api/recordings/gang/stop", post(gang_stop))
        // `/start` + `/stop` stay as HQ aliases for older UI builds.
        .route("/api/recordings/{id}/start", post(start_recording))
        .route("/api/recordings/{id}/stop", post(stop_recording))
        .route("/api/recordings/{id}/proxy/start", post(start_proxy_recording))
        .route("/api/recordings/{id}/proxy/stop", post(stop_proxy_recording))
        .route("/api/recordings/{id}/hq/start", post(start_hq_recording))
        .route("/api/recordings/{id}/hq/stop", post(stop_hq_recording))
        .route("/api/recordings/{id}/name", put(set_rec_name))
        .route("/api/recordings/{id}/category", put(set_rec_category))
        .route("/api/recordings/{id}/schedule", put(set_schedule).delete(clear_schedule))
        .route("/api/srt", get(list_srt))
        .route("/api/srt/{id}", get(get_srt).put(put_srt))
        .route("/api/srt/{id}/start", post(start_srt))
        .route("/api/srt/{id}/stop", post(stop_srt))
        .route("/api/encode/presets", get(list_presets_ui).post(create_preset_ui))
        .route(
            "/api/encode/presets/{id}",
            put(upsert_preset_ui).delete(delete_preset_ui),
        )
        .route("/api/encode/options", get(encode_options))
        .route("/api/playout", get(list_playout_ui))
        .route(
            "/api/playout/media",
            get(list_playout_media).post(upload_playout_media).layer(DefaultBodyLimit::max(
                // file + multipart framing
                (MAX_MEDIA_UPLOAD_BYTES + (1 << 20)) as usize,
            )),
        )
        .route("/api/playout/media/{id}", axum::routing::delete(delete_playout_media))
        .route(
            "/api/playout/{id}",
            get(get_playout_ui).put(put_playout_ui),
        )
        .route("/api/playout/{id}/start", post(start_playout_ui))
        .route("/api/playout/{id}/stop", post(stop_playout_ui))
        .route("/api/playout/{id}/pause", post(pause_playout_ui))
        .route("/api/playout/{id}/resume", post(resume_playout_ui))
        .route("/api/playout/{id}/seek", post(seek_playout_ui))
        .route("/api/playout/{id}/logs", get(playout_logs_ui))
        .route("/api/playout/{id}/tc-loop", get(get_tc_loop).put(put_tc_loop))
        .route("/api/playout/devices", get(playout_devices))
        .route("/api/library/categories", get(lib_categories).post(lib_create_cat))
        .route(
            "/api/library/categories/{name}",
            put(lib_rename_cat).delete(lib_delete_cat),
        )
        .route("/api/library/files", get(lib_files))
        .route(
            "/api/library/file/{category}/{name}",
            get(lib_file_get).delete(lib_file_delete),
        )
        .route("/api/library/move", post(lib_move))
        .route(
            "/api/settings/recordings-path",
            get(get_rec_path).put(set_rec_path),
        )
        .route("/metrics", get(crate::ui::metrics::handler))
        .route("/api/meter/ws", get(crate::ui::meter::meter_ws))
        .route("/api/scope/ws", get(crate::ui::scope_ws::scope_ws))
        .route("/api/system", get(system_status))
        .route("/api/system/history", get(system_history))
        .route("/api/workflows", get(workflows_map))
        .route("/api/workflows/{id}", put(set_workflow_ui))
        .route("/thumb/{id}", get(thumb))
        .route("/thumb/playout/{id}", get(thumb_playout))
}

async fn list_streams(State(st): State<AppState>) -> Json<Value> {
    let st2 = st.clone();
    run_blocking(move || {
        let mut out = Vec::new();
        for ch in st2.orch.list_channels() {
            st2.ui.ensure_channel(ch.id, &ch.name);
            out.push(snapshot::stream_json_from(&ch));
        }
        Json(Value::Array(out))
    })
    .await
}

async fn start_stream(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    // ST 2110 TC uses its own sender; encode can run alongside it.
    let st2110 = tc::st2110_input(st.orch.as_ref(), id).is_some();
    if !st2110 && (st.ui.workflow_mode(id) == "tc" || st.ui.tc(id).enabled) {
        return Err(UiError::bad("stop TC burn-in before starting encode"));
    }
    let st2 = st.clone();
    run_blocking(move || {
        st2.orch.start_capture(id).map_err(UiError::from)?;
        st2.ui.set_encode_wanted(id, true);
        snapshot::stream_json(st2.orch.as_ref(), st2.ui.as_ref(), id)
            .map(Json)
            .ok_or_else(|| UiError::not_found("channel not found"))
    })
    .await
}

async fn stop_stream(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    let st2 = st.clone();
    run_blocking(move || {
        let _ = st2.orch.stop_srt(id);
        let _ = st2.orch.stop_proxy_recording(id);
        let _ = st2.orch.stop_hq_recording(id);
        st2.ui.mark_recording_stopped_role(id, RecordingRole::Proxy);
        st2.ui.mark_recording_stopped_role(id, RecordingRole::Hq);
        st2.orch.stop_capture(id).map_err(UiError::from)?;
        st2.ui.set_encode_wanted(id, false);
        snapshot::stream_json(st2.orch.as_ref(), st2.ui.as_ref(), id)
            .map(Json)
            .ok_or_else(|| UiError::not_found("channel not found"))
    })
    .await
}

async fn stream_logs(Path(_id): Path<u32>) -> Json<Value> {
    Json(json!({ "lines": [] }))
}

#[derive(Deserialize)]
struct PresetBody {
    preset: String,
}

async fn set_stream_preset(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<PresetBody>,
) -> Result<Json<Value>, UiError> {
    let preset = body.preset.trim().to_string();
    let st2 = st.clone();
    run_blocking(move || {
        st2.orch
            .set_encode_preset(id, &preset)
            .map_err(UiError::from)?;
        snapshot::stream_json(st2.orch.as_ref(), st2.ui.as_ref(), id)
            .map(Json)
            .ok_or_else(|| UiError::not_found("channel not found"))
    })
    .await
}

async fn set_stream_record_preset(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<PresetBody>,
) -> Result<Json<Value>, UiError> {
    let preset = body.preset.trim().to_string();
    let st2 = st.clone();
    run_blocking(move || {
        st2.orch
            .set_record_preset(id, &preset)
            .map_err(UiError::from)?;
        snapshot::stream_json(st2.orch.as_ref(), st2.ui.as_ref(), id)
            .map(Json)
            .ok_or_else(|| UiError::not_found("channel not found"))
    })
    .await
}

async fn list_recordings(State(st): State<AppState>) -> Json<Value> {
    let st2 = st.clone();
    run_blocking(move || {
        let mut out = Vec::new();
        for ch in st2.orch.list_channels() {
            out.push(snapshot::recording_json_from(
                st2.ui.as_ref(),
                ch.id,
                Some(&ch),
            ));
        }
        Json(Value::Array(out))
    })
    .await
}

/// Start a REC role using the channel's UI name/category. Proxy files get a
/// `_proxy` suffix (see `Orchestrator::recording_file_name`).
fn start_role_recording(
    st: &AppState,
    id: u32,
    role: RecordingRole,
) -> Result<Json<Value>, UiError> {
    let meta = st.ui.rec_meta(id);
    let name = if meta.name.is_empty() {
        format!("ch{id}")
    } else {
        meta.name.clone()
    };
    let root = st.ui.recordings_dir();
    let cat = library::sanitize_segment(&meta.category)
        .map_err(|_| UiError::bad(format!("invalid recording category {:?}", meta.category)))?;
    let dir = root.join(&cat);
    std::fs::create_dir_all(&dir).map_err(UiError::from)?;
    let stamp = chrono::Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let safe = library::safe_file_label(&name);
    let path = dir
        .join(st.orch.recording_file_name(id, role, &safe, &stamp))
        .to_string_lossy()
        .into_owned();
    let started = match role {
        RecordingRole::Proxy => st
            .orch
            .start_proxy_recording(id, Some(path), Some(name), Some(cat)),
        RecordingRole::Hq => st
            .orch
            .start_hq_recording(id, Some(path), Some(name), Some(cat)),
    };
    started.map_err(UiError::from)?;
    st.ui.mark_recording_started_role(id, role);
    Ok(Json(snapshot::recording_json(
        st.orch.as_ref(),
        st.ui.as_ref(),
        id,
    )))
}

/// Path for a new recording of channel `id` (category + name from its REC meta).
fn recording_path(st: &AppState, id: u32, role: RecordingRole, stamp: &str) -> Result<String, UiError> {
    let meta = st.ui.rec_meta(id);
    let name = if meta.name.is_empty() { format!("ch{id}") } else { meta.name.clone() };
    let cat = library::sanitize_segment(&meta.category)
        .map_err(|_| UiError::bad(format!("invalid recording category {:?}", meta.category)))?;
    let dir = st.ui.recordings_dir().join(&cat);
    std::fs::create_dir_all(&dir).map_err(UiError::from)?;
    let safe = library::safe_file_label(&name);
    Ok(dir.join(st.orch.recording_file_name(id, role, &safe, stamp)).to_string_lossy().into_owned())
}

#[derive(Deserialize)]
struct GangBody {
    ids: Vec<u32>,
    /// Also start / stop the proxy recordings (not frame-exact).
    #[serde(default)]
    proxy: bool,
}

/// Ganged start lead: every channel is armed before its first frame arrives.
const GANG_LEAD_NS: u128 = 600_000_000;
const GANG_STOP_LEAD_NS: u128 = 200_000_000;

/// The current ISO group, shared by every browser.
struct Gang {
    ids: Vec<u32>,
    proxy: bool,
    start_at_tai_ns: u128,
    armed: std::time::Instant,
    started_at: DateTime<Utc>,
}

static GANG: std::sync::Mutex<Option<Gang>> = std::sync::Mutex::new(None);

/// `GET /api/recordings/gang` — the ISO group and which of its channels still record.
/// The group ends once none of them records (after a short grace while arming).
async fn gang_status(State(st): State<AppState>) -> Json<Value> {
    let hq: Vec<u32> = st.orch.list_channels().iter().filter(|c| c.hq_recording).map(|c| c.id).collect();
    let mut g = GANG.lock().unwrap_or_else(|e| e.into_inner());
    let Some(gang) = g.as_ref() else {
        return Json(json!({ "gang": null }));
    };
    let live: Vec<u32> = gang.ids.iter().copied().filter(|id| hq.contains(id)).collect();
    if live.is_empty() && gang.armed.elapsed() > std::time::Duration::from_secs(5) {
        *g = None;
        return Json(json!({ "gang": null }));
    }
    Json(json!({ "gang": {
        "ids": gang.ids,
        "proxy": gang.proxy,
        "recording": live,
        "start_at_tai_ns": gang.start_at_tai_ns.to_string(),
        "started_at": gang.started_at.to_rfc3339(),
    }}))
}

/// `POST /api/recordings/gang/start` — ISO recordings of several channels
/// starting on the same frame (same timecode, same length when stopped
/// together). ST 2110 mezz HQ is frame-exact; proxies start best-effort.
async fn gang_start(State(st): State<AppState>, Json(body): Json<GangBody>) -> Result<Json<Value>, UiError> {
    if body.ids.is_empty() {
        return Err(UiError::bad("no channels"));
    }
    let st2 = st.clone();
    run_blocking(move || {
        let tai = roc_st2110::clock::tai_now_ns().ok_or_else(|| UiError::bad("no system clock"))?;
        let start_at = tai + GANG_LEAD_NS;
        let stamp = chrono::Utc::now().format("%Y%m%d_%H%M%S").to_string();
        let mut results = Vec::new();
        for &id in &body.ids {
            let r = recording_path(&st2, id, RecordingRole::Hq, &stamp).and_then(|path| {
                st2.orch.start_hq_recording_at(id, path, Some(start_at)).map_err(UiError::from)
            });
            match r {
                Ok(_) => {
                    st2.ui.mark_recording_started_role(id, RecordingRole::Hq);
                    results.push(json!({"id": id, "ok": true}));
                }
                Err(e) => results.push(json!({"id": id, "ok": false, "error": e.message})),
            }
        }
        // Every HQ recording is armed before any proxy starts: proxy attaches are
        // slow and would push late channels past `start_at`.
        let armed_late = roc_st2110::clock::tai_now_ns().is_some_and(|t| t + 120_000_000 > start_at);
        if armed_late {
            tracing::warn!(channels = ?body.ids, "gang: arming ran past the start lead; late channels start a few frames later");
        }
        if body.proxy {
            for r in &results {
                let Some(id) = r["id"].as_u64().map(|i| i as u32).filter(|_| r["ok"] == true) else { continue };
                if let Err(e) = start_role_recording(&st2, id, RecordingRole::Proxy) {
                    tracing::warn!(channel = id, error = %e.message, "gang: proxy start failed");
                }
            }
        }
        let started: Vec<u32> =
            results.iter().filter(|r| r["ok"] == true).filter_map(|r| r["id"].as_u64().map(|i| i as u32)).collect();
        if !started.is_empty() {
            *GANG.lock().unwrap_or_else(|e| e.into_inner()) = Some(Gang {
                ids: started,
                proxy: body.proxy,
                start_at_tai_ns: start_at,
                armed: std::time::Instant::now(),
                started_at: Utc::now(),
            });
        }
        tracing::info!(channels = ?body.ids, start_at_tai_ns = %start_at, "ganged recording armed");
        Ok(Json(json!({"start_at_tai_ns": start_at.to_string(), "results": results})))
    })
    .await
}

/// `POST /api/recordings/gang/stop` — end several recordings on the same frame.
async fn gang_stop(State(st): State<AppState>, Json(body): Json<GangBody>) -> Result<Json<Value>, UiError> {
    let st2 = st.clone();
    run_blocking(move || {
        let tai = roc_st2110::clock::tai_now_ns().ok_or_else(|| UiError::bad("no system clock"))?;
        let at = tai + GANG_STOP_LEAD_NS;
        // Each stop waits for its file to close: all in parallel.
        let results: Vec<Value> = std::thread::scope(|sc| {
            let handles: Vec<_> = body
                .ids
                .iter()
                .map(|&id| {
                    let st3 = &st2;
                    let proxy = body.proxy;
                    sc.spawn(move || {
                        let r = st3.orch.stop_hq_recording_at(id, Some(at));
                        if r.is_ok() {
                            st3.ui.mark_recording_stopped_role(id, RecordingRole::Hq);
                        }
                        if proxy {
                            let _ = stop_role_recording(st3, id, RecordingRole::Proxy);
                        }
                        match r {
                            Ok(_) => json!({"id": id, "ok": true}),
                            Err(e) => json!({"id": id, "ok": false, "error": e.to_string()}),
                        }
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| json!({"ok": false}))).collect()
        });
        Ok(Json(json!({"stop_at_tai_ns": at.to_string(), "results": results})))
    })
    .await
}

fn stop_role_recording(
    st: &AppState,
    id: u32,
    role: RecordingRole,
) -> Result<Json<Value>, UiError> {
    let stopped = match role {
        RecordingRole::Proxy => st.orch.stop_proxy_recording(id),
        RecordingRole::Hq => st.orch.stop_hq_recording(id),
    };
    stopped.map_err(UiError::from)?;
    st.ui.mark_recording_stopped_role(id, role);
    Ok(Json(snapshot::recording_json(
        st.orch.as_ref(),
        st.ui.as_ref(),
        id,
    )))
}

/// `POST /api/recordings/{id}/start` — alias for HQ start.
async fn start_recording(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    let st2 = st.clone();
    run_blocking(move || start_role_recording(&st2, id, RecordingRole::Hq)).await
}

/// `POST /api/recordings/{id}/stop` — alias for HQ stop.
async fn stop_recording(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    let st2 = st.clone();
    run_blocking(move || stop_role_recording(&st2, id, RecordingRole::Hq)).await
}

async fn start_proxy_recording(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    let st2 = st.clone();
    run_blocking(move || start_role_recording(&st2, id, RecordingRole::Proxy)).await
}

async fn stop_proxy_recording(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    let st2 = st.clone();
    run_blocking(move || stop_role_recording(&st2, id, RecordingRole::Proxy)).await
}

async fn start_hq_recording(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    let st2 = st.clone();
    run_blocking(move || start_role_recording(&st2, id, RecordingRole::Hq)).await
}

async fn stop_hq_recording(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    let st2 = st.clone();
    run_blocking(move || stop_role_recording(&st2, id, RecordingRole::Hq)).await
}

#[derive(Deserialize)]
struct NameBody {
    name: String,
}

async fn set_rec_name(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<NameBody>,
) -> Result<Json<Value>, UiError> {
    if body.name.chars().any(|c| c.is_control()) || body.name.len() > 200 {
        return Err(UiError::bad("invalid recording name"));
    }
    st.ui.set_rec_name(id, body.name);
    Ok(Json(snapshot::recording_json(
        st.orch.as_ref(),
        st.ui.as_ref(),
        id,
    )))
}

#[derive(Deserialize)]
struct CategoryBody {
    category: String,
}

async fn set_rec_category(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<CategoryBody>,
) -> Result<Json<Value>, UiError> {
    if body.category.trim().is_empty() {
        return Err(UiError::bad("category required"));
    }
    let category = library::sanitize_segment(&body.category)
        .map_err(|_| UiError::bad("invalid category name"))?;
    st.ui.set_rec_category(id, category);
    Ok(Json(snapshot::recording_json(
        st.orch.as_ref(),
        st.ui.as_ref(),
        id,
    )))
}

#[derive(Deserialize)]
struct ScheduleBody {
    start_at: DateTime<Utc>,
    stop_at: DateTime<Utc>,
    #[serde(default)]
    arm_proxy: bool,
    #[serde(default = "default_arm_hq")]
    arm_hq: bool,
}

fn default_arm_hq() -> bool {
    true
}

async fn set_schedule(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<ScheduleBody>,
) -> Result<Json<Value>, UiError> {
    if body.stop_at <= body.start_at {
        return Err(UiError::bad("stop_at must be after start_at"));
    }
    st.ui
        .set_schedule(id, body.start_at, body.stop_at, body.arm_proxy, body.arm_hq);
    Ok(Json(snapshot::recording_json(
        st.orch.as_ref(),
        st.ui.as_ref(),
        id,
    )))
}

async fn clear_schedule(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Json<Value> {
    st.ui.clear_schedule(id);
    Json(snapshot::recording_json(
        st.orch.as_ref(),
        st.ui.as_ref(),
        id,
    ))
}

async fn list_srt(State(st): State<AppState>) -> Json<Value> {
    let st2 = st.clone();
    run_blocking(move || {
        let channels = st2.orch.list_channels();
        let tc_by_id: std::collections::HashMap<u32, _> = st2
            .orch
            .list_tc_loops()
            .into_iter()
            .map(|t| (t.id, t))
            .collect();
        let mut out = Vec::new();
        for ch in &channels {
            out.push(snapshot::srt_json_from(
                st2.ui.as_ref(),
                ch.id,
                Some(ch),
                tc_by_id.get(&ch.id),
            ));
        }
        Json(Value::Array(out))
    })
    .await
}

async fn get_srt(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Json<Value> {
    Json(snapshot::srt_json(st.orch.as_ref(), st.ui.as_ref(), id))
}

#[derive(Deserialize)]
struct SrtUpdate {
    mode: Option<String>,
    port: Option<u16>,
    target: Option<String>,
    passphrase: Option<String>,
    latency_ms: Option<u32>,
}

async fn put_srt(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<SrtUpdate>,
) -> Result<Json<Value>, UiError> {
    validate_srt_fields(body.target.as_deref(), body.passphrase.as_deref())?;
    let mut s = st.ui.srt(id);
    if let Some(m) = body.mode {
        s.mode = m;
    }
    if let Some(p) = body.port {
        s.port = p;
    }
    if let Some(t) = body.target {
        s.target = t;
    }
    if let Some(p) = body.passphrase {
        s.passphrase = p;
    }
    if let Some(l) = body.latency_ms {
        s.latency_ms = l;
    }
    st.ui.set_srt(id, s);
    Ok(Json(snapshot::srt_json(st.orch.as_ref(), st.ui.as_ref(), id)))
}

/// SRT target / passphrase end up in a GStreamer URI; reject anything that
/// could break out of it. Empty target is allowed (clears it).
fn validate_srt_fields(target: Option<&str>, passphrase: Option<&str>) -> Result<(), UiError> {
    if let Some(t) = target.map(str::trim).filter(|t| !t.is_empty()) {
        roc_pipelines::validate_srt_target(t).map_err(UiError::from)?;
    }
    if let Some(p) = passphrase {
        if p.len() > 79 || p.chars().any(|c| c.is_control()) {
            return Err(UiError::bad("SRT passphrase must be at most 79 printable characters"));
        }
    }
    Ok(())
}

async fn start_srt(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    let url = st.ui.srt_output_url(id).map_err(UiError::from)?;
    let st2 = st.clone();
    run_blocking(move || {
        st2.orch
            .start_srt(id, Some(url))
            .map_err(UiError::from)?;
        Ok(Json(snapshot::srt_json(
            st2.orch.as_ref(),
            st2.ui.as_ref(),
            id,
        )))
    })
    .await
}

async fn stop_srt(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    let st2 = st.clone();
    run_blocking(move || {
        st2.orch.stop_srt(id).map_err(UiError::from)?;
        Ok(Json(snapshot::srt_json(
            st2.orch.as_ref(),
            st2.ui.as_ref(),
            id,
        )))
    })
    .await
}

async fn list_presets_ui(State(st): State<AppState>) -> Json<Value> {
    let presets: Vec<Value> = st
        .orch
        .list_presets()
        .iter()
        .map(|(id, p)| {
            json!({
                "id": id,
                "label": p.label,
                "video_codec": p.video_codec,
                "video_bitrate": p.video_bitrate,
                "video_maxrate": p.video_maxrate.clone().unwrap_or_default(),
                "video_bufsize": p.video_bufsize.clone().unwrap_or_default(),
                "video_preset": p.video_preset,
                "video_gop": p.video_gop,
                "audio_bitrate": p.audio_bitrate,
                "audio_channels": p.audio_channels,
                "used_by": st.orch.preset_users(id),
            })
        })
        .collect();
    Json(Value::Array(presets))
}

#[derive(Deserialize)]
struct PresetDef {
    id: Option<String>,
    label: Option<String>,
    video_codec: Option<String>,
    video_bitrate: String,
    video_maxrate: Option<String>,
    video_bufsize: Option<String>,
    video_preset: Option<String>,
    video_gop: Option<u32>,
    audio_bitrate: Option<String>,
    audio_channels: Option<u32>,
}

fn to_preset(id: &str, body: PresetDef) -> roc_config::EncodePreset {
    roc_config::EncodePreset {
        label: body
            .label
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| id.to_string()),
        video_codec: body.video_codec.unwrap_or_default(),
        video_bitrate: body.video_bitrate,
        video_maxrate: body.video_maxrate.filter(|s| !s.trim().is_empty()),
        video_bufsize: body.video_bufsize.filter(|s| !s.trim().is_empty()),
        video_preset: body.video_preset.unwrap_or_default(),
        video_gop: body.video_gop.unwrap_or(0),
        audio_bitrate: body.audio_bitrate.unwrap_or_default(),
        audio_channels: body.audio_channels.unwrap_or(0),
    }
}

async fn create_preset_ui(
    State(st): State<AppState>,
    Json(body): Json<PresetDef>,
) -> Result<Json<Value>, UiError> {
    let id = body
        .id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| UiError::bad("id is required"))?;
    let saved = st
        .orch
        .upsert_preset(&id, to_preset(&id, body), true)
        .map_err(UiError::from)?;
    Ok(Json(json!({
        "id": id,
        "label": saved.label,
        "video_codec": saved.video_codec,
        "video_bitrate": saved.video_bitrate,
        "video_maxrate": saved.video_maxrate.unwrap_or_default(),
        "video_bufsize": saved.video_bufsize.unwrap_or_default(),
        "video_preset": saved.video_preset,
        "video_gop": saved.video_gop,
        "audio_bitrate": saved.audio_bitrate,
        "audio_channels": saved.audio_channels,
    })))
}

async fn upsert_preset_ui(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<PresetDef>,
) -> Result<Json<Value>, UiError> {
    let saved = st
        .orch
        .upsert_preset(&id, to_preset(&id, body), false)
        .map_err(UiError::from)?;
    Ok(Json(json!({
        "id": id,
        "label": saved.label,
        "video_codec": saved.video_codec,
        "video_bitrate": saved.video_bitrate,
        "video_maxrate": saved.video_maxrate.unwrap_or_default(),
        "video_bufsize": saved.video_bufsize.unwrap_or_default(),
        "video_preset": saved.video_preset,
        "video_gop": saved.video_gop,
        "audio_bitrate": saved.audio_bitrate,
        "audio_channels": saved.audio_channels,
    })))
}

async fn delete_preset_ui(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, UiError> {
    st.orch.delete_preset(&id).map_err(UiError::from)?;
    Ok(Json(json!({ "status": "deleted", "id": id })))
}

async fn encode_options() -> Json<Value> {
    Json(json!({
        "codecs": [
            {
                "id": "h264_nvenc",
                "label": "H.264 NVENC",
                "presets": [
                    {"id": "p1", "label": "P1 fastest"},
                    {"id": "p4", "label": "P4 HQ"},
                    {"id": "llhq", "label": "Low-latency HQ"}
                ]
            },
            {
                "id": "hevc_nvenc",
                "label": "HEVC NVENC",
                "presets": [
                    {"id": "p4", "label": "P4 HQ"},
                    {"id": "llhq", "label": "Low-latency HQ"}
                ]
            },
            {
                "id": "avenc_dnxhd",
                "label": "DNxHD (mezz REC)",
                "presets": [
                    {"id": "sq", "label": "SQ (8-bit)"},
                    {"id": "hq", "label": "HQ (8-bit)"},
                    {"id": "hqx", "label": "HQX (10-bit)"}
                ]
            },
            {
                "id": "avenc_prores_ks",
                "label": "ProRes (mezz REC)",
                "presets": [
                    {"id": "proxy", "label": "Proxy"},
                    {"id": "lt", "label": "LT"},
                    {"id": "standard", "label": "422"},
                    {"id": "hq", "label": "HQ"}
                ]
            }
        ]
    }))
}

async fn list_playout_ui(State(st): State<AppState>) -> Json<Value> {
    Json(Value::Array(snapshot::playout_json(
        st.orch.as_ref(),
        st.ui.as_ref(),
    )))
}

fn playout_client_json(st: &AppState, id: u32) -> Result<Value, UiError> {
    snapshot::playout_json(st.orch.as_ref(), st.ui.as_ref())
        .into_iter()
        .find(|v| v.get("id").and_then(|x| x.as_u64()) == Some(id as u64))
        .ok_or_else(|| UiError::not_found("playout not found"))
}

async fn get_playout_ui(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    Ok(Json(playout_client_json(&st, id)?))
}

#[derive(Deserialize)]
struct PlayoutUpdateBody {
    name: Option<String>,
    format_code: Option<String>,
    source: Option<String>,
    file_id: Option<String>,
    #[serde(rename = "loop")]
    loop_file: Option<bool>,
    mark_in_sec: Option<f64>,
    /// JSON `null` clears the out point; omit to leave unchanged.
    #[serde(default, deserialize_with = "deserialize_optional_mark_out")]
    mark_out_sec: Option<Option<f64>>,
    mode: Option<String>,
    port: Option<u16>,
    target: Option<String>,
    passphrase: Option<String>,
    latency_ms: Option<u32>,
}

fn deserialize_optional_mark_out<'de, D>(deserializer: D) -> Result<Option<Option<f64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<f64>::deserialize(deserializer)?))
}

fn normalize_marks(meta: &mut crate::ui::state::PlayoutMeta) {
    if !meta.mark_in_sec.is_finite() || meta.mark_in_sec < 0.0 {
        meta.mark_in_sec = 0.0;
    }
    if let Some(dur) = meta.duration_sec {
        if dur.is_finite() && dur > 0.0 {
            meta.mark_in_sec = meta.mark_in_sec.min(dur);
        }
    }
    if let Some(out) = meta.mark_out_sec {
        if !out.is_finite() || out <= meta.mark_in_sec {
            meta.mark_out_sec = None;
        } else if let Some(dur) = meta.duration_sec {
            if dur.is_finite() && out > dur {
                meta.mark_out_sec = Some(dur);
            }
        }
    }
}

fn refresh_file_duration(st: &AppState, meta: &mut crate::ui::state::PlayoutMeta) {
    if meta.source != "file" || meta.file_id.trim().is_empty() {
        return;
    }
    let Ok(path) = resolve_playout_file_path(st, &meta.file_id) else {
        return;
    };
    if let Some(dur) = roc_pipelines::probe_file_duration(&path, 2500) {
        meta.duration_sec = Some(dur);
        normalize_marks(meta);
    }
    let audio = roc_pipelines::probe_playout_audio(&path);
    meta.video_codec = audio.video_codec;
    meta.audio_codec = audio.audio_codec;
    meta.audio_tracks = audio.audio_tracks as u32;
    meta.audio_channels = audio.audio_channels;
}

fn apply_playout_file_control(st: &AppState, id: u32, meta: &crate::ui::state::PlayoutMeta) {
    let client_id = format!("decode-{id}");
    let _ = st.orch.set_playout_file_control(
        &client_id,
        roc_pipelines::PlayoutFileControl {
            loop_file: meta.loop_file,
            mark_in_sec: meta.mark_in_sec,
            mark_out_sec: meta.mark_out_sec,
        },
    );
}

async fn put_playout_ui(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<PlayoutUpdateBody>,
) -> Result<Json<Value>, UiError> {
    validate_srt_fields(body.target.as_deref(), body.passphrase.as_deref())?;
    // Probing the file (duration / codecs) blocks for up to a few seconds.
    run_blocking(move || put_playout_blocking(st, id, body)).await
}

fn put_playout_blocking(
    st: AppState,
    id: u32,
    body: PlayoutUpdateBody,
) -> Result<Json<Value>, UiError> {
    let client_id = format!("decode-{id}");
    if !st.orch.cfg.playout.iter().any(|c| c.id == client_id) {
        return Err(UiError::not_found("playout not found"));
    }
    let cfg_name = st
        .orch
        .cfg
        .playout
        .iter()
        .find(|c| c.id == client_id)
        .map(|c| c.name.clone())
        .unwrap_or_else(|| format!("Decode {id}"));
    st.ui.ensure_playout(id, &cfg_name);
    let mut meta = st.ui.playout(id);
    let mut file_changed = false;
    if let Some(n) = body.name {
        meta.name = n;
    }
    if let Some(fc) = body.format_code {
        meta.format_code = if fc.trim().is_empty() {
            "auto".into()
        } else {
            fc
        };
    }
    if let Some(s) = body.source {
        meta.source = if s == "file" { "file".into() } else { "srt".into() };
    }
    if let Some(f) = body.file_id {
        if f != meta.file_id {
            file_changed = true;
            meta.duration_sec = None;
            meta.video_codec.clear();
            meta.audio_codec.clear();
            meta.audio_tracks = 0;
            meta.audio_channels = 0;
            meta.mark_in_sec = 0.0;
            meta.mark_out_sec = None;
        }
        meta.file_id = f;
    }
    if let Some(l) = body.loop_file {
        meta.loop_file = l;
    }
    if let Some(v) = body.mark_in_sec {
        meta.mark_in_sec = v;
    }
    if let Some(out) = body.mark_out_sec {
        meta.mark_out_sec = out;
    }
    if let Some(m) = body.mode {
        meta.mode = if m == "listener" {
            "listener".into()
        } else {
            "caller".into()
        };
    }
    if let Some(p) = body.port {
        meta.port = p;
    }
    if let Some(t) = body.target {
        meta.target = t;
    }
    if let Some(p) = body.passphrase {
        meta.passphrase = p;
    }
    if let Some(l) = body.latency_ms {
        meta.latency_ms = l;
    }
    if file_changed || meta.source == "file" {
        refresh_file_duration(&st, &mut meta);
    } else {
        normalize_marks(&mut meta);
    }
    st.ui.set_playout(id, meta.clone());
    apply_playout_file_control(&st, id, &meta);
    Ok(Json(playout_client_json(&st, id)?))
}

#[derive(Deserialize)]
struct PlayoutStartBody {
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    format_code: Option<String>,
}

fn resolve_playout_file_path(st: &AppState, file_id: &str) -> Result<String, UiError> {
    let file_id = file_id.trim();
    if file_id.is_empty() {
        return Err(UiError::bad("file_id required for file source"));
    }
    if let Some(rest) = file_id.strip_prefix("lib:") {
        let decoded = percent_decode_simple(rest);
        let (cat, name) = decoded
            .split_once('/')
            .ok_or_else(|| UiError::bad("invalid library file ref"))?;
        let path = library::file_path(&st.ui.recordings_dir(), cat, name).map_err(UiError::from)?;
        return Ok(path.to_string_lossy().into_owned());
    }
    if let Some(path) = st.playout_media.path_for(file_id) {
        return Ok(path.to_string_lossy().into_owned());
    }
    // No absolute-path passthrough: only library refs and uploaded media.
    Err(UiError::bad(format!("media `{file_id}` not found")))
}

fn percent_decode_simple(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h = match bytes[i + 1] {
                b'0'..=b'9' => bytes[i + 1] - b'0',
                b'a'..=b'f' => bytes[i + 1] - b'a' + 10,
                b'A'..=b'F' => bytes[i + 1] - b'A' + 10,
                _ => {
                    out.push(bytes[i]);
                    i += 1;
                    continue;
                }
            };
            let l = match bytes[i + 2] {
                b'0'..=b'9' => bytes[i + 2] - b'0',
                b'a'..=b'f' => bytes[i + 2] - b'a' + 10,
                b'A'..=b'F' => bytes[i + 2] - b'A' + 10,
                _ => {
                    out.push(bytes[i]);
                    i += 1;
                    continue;
                }
            };
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_playout_source(st: &AppState, id: u32, body: &PlayoutStartBody) -> Result<(String, Option<String>), UiError> {
    if let Some(s) = body
        .source
        .as_ref()
        .or(body.target.as_ref())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        let resolved = if s.starts_with("srt://") {
            roc_pipelines::validate_srt_target(&s).map_err(UiError::from)?;
            s
        } else {
            resolve_playout_file_path(st, &s)?
        };
        return Ok((resolved, body.format_code.clone()));
    }
    let client_id = format!("decode-{id}");
    let cfg_name = st
        .orch
        .cfg
        .playout
        .iter()
        .find(|c| c.id == client_id)
        .map(|c| c.name.clone())
        .unwrap_or_else(|| format!("Decode {id}"));
    st.ui.ensure_playout(id, &cfg_name);
    let meta = st.ui.playout(id);
    let format_code = body
        .format_code
        .clone()
        .or_else(|| {
            if meta.format_code.is_empty() {
                Some("auto".into())
            } else {
                Some(meta.format_code.clone())
            }
        });
    if meta.source == "file" {
        let path = resolve_playout_file_path(st, &meta.file_id)?;
        Ok((path, format_code))
    } else {
        let url = st.ui.playout_srt_url(id).map_err(UiError::from)?;
        Ok((url, format_code))
    }
}

async fn start_playout_ui(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    body: Result<Json<PlayoutStartBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, UiError> {
    if st.ui.workflow_mode(id) == "tc" || st.ui.tc(id).enabled {
        return Err(UiError::bad("stop TC burn-in before starting decode"));
    }
    let body = body.ok().map(|j| j.0).unwrap_or(PlayoutStartBody {
        source: None,
        target: None,
        format_code: None,
    });
    run_blocking(move || {
        let client_id = format!("decode-{id}");
        let (source, format_code) = resolve_playout_source(&st, id, &body)?;
        st.orch
            .start_playout(&client_id, source, format_code)
            .map_err(UiError::from)?;
        let mut meta = st.ui.playout(id);
        if meta.source == "file" {
            refresh_file_duration(&st, &mut meta);
            st.ui.set_playout(id, meta.clone());
            apply_playout_file_control(&st, id, &meta);
            if meta.mark_in_sec > 0.05 {
                let _ = st.orch.seek_playout(&client_id, meta.mark_in_sec);
            }
        }
        Ok(Json(playout_client_json(&st, id)?))
    })
    .await
}

async fn stop_playout_ui(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    run_blocking(move || {
        let client_id = format!("decode-{id}");
        st.orch.stop_playout(&client_id).map_err(UiError::from)?;
        Ok(Json(playout_client_json(&st, id)?))
    })
    .await
}

async fn pause_playout_ui(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    run_blocking(move || {
        let client_id = format!("decode-{id}");
        st.orch.pause_playout(&client_id).map_err(UiError::from)?;
        Ok(Json(playout_client_json(&st, id)?))
    })
    .await
}

async fn resume_playout_ui(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    run_blocking(move || {
        let client_id = format!("decode-{id}");
        st.orch.resume_playout(&client_id).map_err(UiError::from)?;
        Ok(Json(playout_client_json(&st, id)?))
    })
    .await
}

#[derive(Deserialize)]
struct PlayoutSeekBody {
    position_sec: f64,
}

async fn seek_playout_ui(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<PlayoutSeekBody>,
) -> Result<Json<Value>, UiError> {
    if !body.position_sec.is_finite() || body.position_sec < 0.0 {
        return Err(UiError::bad("position_sec must be a non-negative number"));
    }
    run_blocking(move || {
        let client_id = format!("decode-{id}");
        st.orch
            .seek_playout(&client_id, body.position_sec)
            .map_err(UiError::from)?;
        Ok(Json(playout_client_json(&st, id)?))
    })
    .await
}

async fn playout_logs_ui(Path(id): Path<u32>) -> Json<Value> {
    Json(json!({
        "id": id,
        "lines": [
            format!("playout decode-{id}: logs not yet wired to GST bus"),
        ],
    }))
}

fn playout_format_list() -> Vec<Value> {
    vec![
        json!({"code": "auto", "label": "Auto (from source)", "width": 1920, "height": 1080, "fps": 50, "interlaced": false}),
        json!({"code": "Hp50", "label": "1080p50", "width": 1920, "height": 1080, "fps": 50, "interlaced": false}),
        json!({"code": "Hi50", "label": "1080i50 → 1080p50 OUT", "width": 1920, "height": 1080, "fps": 25, "interlaced": true}),
        json!({"code": "Hp25", "label": "1080p25", "width": 1920, "height": 1080, "fps": 25, "interlaced": false}),
        json!({"code": "Hp59.94", "label": "1080p59.94", "width": 1920, "height": 1080, "fps": 59.94, "interlaced": false}),
        json!({"code": "Hi59.94", "label": "1080i59.94 → 1080p59.94 OUT", "width": 1920, "height": 1080, "fps": 29.97, "interlaced": true}),
    ]
}

async fn playout_devices(State(st): State<AppState>) -> Json<Value> {
    let formats = playout_format_list();
    let st2 = st.clone();
    let formats2 = formats.clone();
    let mut devices = run_blocking(move || {
        let mut devices = Vec::new();
        if let Ok(report) = st2.orch.probe() {
            let notes = report.notes.join("\n");
            for d in report.devices {
                if matches!(
                    d.direction,
                    roc_devices::DeviceDirection::Output | roc_devices::DeviceDirection::Unknown
                ) {
                    devices.push(json!({
                        "name": d.name,
                        "label": d.name,
                        "open_name": d.name,
                        "formats": formats2.clone(),
                        "probe_log": notes.clone(),
                    }));
                }
            }
            let mut seen = std::collections::HashSet::new();
            devices.retain(|d| {
                let name = d.get("name").and_then(|n| n.as_str()).unwrap_or("");
                seen.insert(name.to_string())
            });
        }
        devices
    })
    .await;
    if devices.is_empty() {
        for p in &st.orch.cfg.playout {
            devices.push(json!({
                "name": p.device,
                "label": p.device,
                "open_name": p.device,
                "formats": formats.clone(),
                "probe_log": "",
            }));
        }
    }
    Json(Value::Array(devices))
}

async fn lib_categories(State(st): State<AppState>) -> Result<Json<Value>, UiError> {
    let root = st.ui.recordings_dir();
    Ok(Json(Value::Array(
        library::list_categories(&root).map_err(UiError::from)?,
    )))
}

#[derive(Deserialize)]
struct CatName {
    name: String,
}

async fn lib_create_cat(
    State(st): State<AppState>,
    Json(body): Json<CatName>,
) -> Result<Json<Value>, UiError> {
    let root = st.ui.recordings_dir();
    Ok(Json(
        library::create_category(&root, &body.name).map_err(UiError::from)?,
    ))
}

async fn lib_rename_cat(
    State(st): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<CatName>,
) -> Result<Json<Value>, UiError> {
    let root = st.ui.recordings_dir();
    Ok(Json(
        library::rename_category(&root, &name, &body.name).map_err(UiError::from)?,
    ))
}

async fn lib_delete_cat(
    State(st): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<Value>, UiError> {
    let root = st.ui.recordings_dir();
    library::delete_category(&root, &name).map_err(UiError::from)?;
    Ok(Json(json!({ "status": "deleted" })))
}

#[derive(Deserialize)]
struct FilesQuery {
    category: Option<String>,
}

async fn lib_files(
    State(st): State<AppState>,
    Query(q): Query<FilesQuery>,
) -> Result<Json<Value>, UiError> {
    let root = st.ui.recordings_dir();
    Ok(Json(Value::Array(
        library::list_files(&root, q.category.as_deref().unwrap_or(""))
            .map_err(UiError::from)?,
    )))
}

async fn lib_file_get(
    State(st): State<AppState>,
    Path((category, name)): Path<(String, String)>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    req: Request,
) -> Result<Response, UiError> {
    let root = st.ui.recordings_dir();
    let path = library::file_path(&root, &category, &name).map_err(UiError::from)?;
    let ctype = library::content_type_for(&path);
    // ServeFile handles Range / If-Range / HEAD, so <video> can seek.
    let served = ServeFile::new(&path)
        .oneshot(req)
        .await
        .map_err(|e| UiError::from(anyhow::anyhow!("serve file: {e}")))?;
    let mut res = served.map(axum::body::Body::new);
    if res.status().is_success() {
        res.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(ctype),
        );
    }
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    if q.get("download").map(|s| s.as_str()) == Some("1") {
        let ascii: String = name
            .chars()
            .map(|c| if (c.is_ascii_graphic() || c == ' ') && c != '"' && c != '\\' { c } else { '_' })
            .collect();
        let disp = format!(
            "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
            percent_encode_rfc5987(&name)
        );
        if let Ok(v) = header::HeaderValue::from_str(&disp) {
            res.headers_mut().insert(header::CONTENT_DISPOSITION, v);
        }
    }
    Ok(res)
}

fn percent_encode_rfc5987(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn lib_file_delete(
    State(st): State<AppState>,
    Path((category, name)): Path<(String, String)>,
) -> Result<Json<Value>, UiError> {
    let root = st.ui.recordings_dir();
    library::delete_file(&root, &category, &name).map_err(UiError::from)?;
    Ok(Json(json!({ "status": "deleted" })))
}

#[derive(Deserialize)]
struct MoveBody {
    from_category: String,
    to_category: String,
    name: String,
}

async fn lib_move(
    State(st): State<AppState>,
    Json(body): Json<MoveBody>,
) -> Result<Json<Value>, UiError> {
    let root = st.ui.recordings_dir();
    Ok(Json(
        library::move_file(&root, &body.from_category, &body.to_category, &body.name)
            .map_err(UiError::from)?,
    ))
}

async fn get_rec_path(State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "path": st.ui.recordings_dir().display().to_string() }))
}

#[derive(Deserialize)]
struct PathBody {
    path: String,
}

async fn set_rec_path(
    State(st): State<AppState>,
    Json(body): Json<PathBody>,
) -> Result<Json<Value>, UiError> {
    let p = st
        .ui
        .set_recordings_dir(PathBuf::from(body.path))
        .map_err(UiError::from)?;
    st.sys.set_disk_path(p.clone());
    Ok(Json(json!({ "path": p.display().to_string() })))
}

async fn system_status(State(st): State<AppState>) -> Json<Value> {
    // Keep disk path aligned with current recordings root (next sample picks it up).
    let rec = st.ui.recordings_dir();
    if st.sys.disk_path() != rec {
        st.sys.set_disk_path(rec);
    }
    let st2 = st.clone();
    let (snap, inputs) = run_blocking(move || (st2.sys.snapshot(), input_rows(&st2.orch))).await;
    let h = st.orch.health();
    let mut v = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "nvenc_used".into(),
            h.get("nvenc_used").cloned().unwrap_or(json!(0)),
        );
        obj.insert(
            "nvenc_limit".into(),
            h.get("nvenc_limit").cloned().unwrap_or(json!(8)),
        );
        obj.insert("inputs".into(), Value::Array(inputs));
        obj.insert("ok".into(), json!(true));
        obj.insert("backend".into(), json!("media_engine"));
    }
    Json(v)
}

/// Per channel: what the DeckLink card sees on its input (SDK status) next to
/// what the encode / TC pipeline is doing with it.
fn input_rows(orch: &crate::orchestrator::Orchestrator) -> Vec<Value> {
    let tc: std::collections::HashMap<u32, roc_pipelines::TcLoopSnapshot> = orch
        .list_tc_loops()
        .into_iter()
        .map(|t| (t.id, t))
        .collect();
    let mut rows: Vec<Value> = orch
        .list_channel_meters()
        .into_iter()
        .map(|ch| {
            let device = orch
                .channel_config(ch.id)
                .map(|c| c.device)
                .unwrap_or_default();
            let card = if device.trim().is_empty() {
                None
            } else {
                roc_pipelines::card_status_for_device(&device)
            };
            let tc_row = tc.get(&ch.id).map(|t| {
                json!({
                    "status": match t.status {
                        roc_pipelines::TcLoopStatus::Off => "off",
                        roc_pipelines::TcLoopStatus::Running => "running",
                        roc_pipelines::TcLoopStatus::Restarting => "restarting",
                        roc_pipelines::TcLoopStatus::Error => "error",
                    },
                    "mode": t.mode,
                })
            });
            json!({
                "id": ch.id,
                "name": ch.name,
                "device": device,
                "card": card.map(|c| json!({
                    "locked": c.locked,
                    "detected_mode": c.detected_mode,
                    "current_mode": c.current_mode,
                })),
                "encode": {
                    "status": roc_pipelines::status_label(ch.status),
                    "locked_mode": ch.locked_mode,
                    "bitrate_kbps": ch.video_bitrate_kbps,
                    "srt": ch.srt,
                    "srt_kbps": ch.srt_bitrate_kbps,
                    "recording": ch.recording,
                },
                "tc": tc_row,
            })
        })
        .collect();
    rows.sort_by_key(|r| r.get("id").and_then(|v| v.as_u64()).unwrap_or(0));
    rows
}

async fn system_history(State(st): State<AppState>) -> Json<Value> {
    Json(json!({
        "interval_ms": crate::ui::sysmetrics::SAMPLE_EVERY.as_millis() as u64,
        "points": st.sys.history(),
    }))
}

async fn list_playout_media(State(st): State<AppState>) -> Json<Value> {
    let items: Vec<Value> = st
        .playout_media
        .list()
        .into_iter()
        .map(|it| {
            json!({
                "id": it.id,
                "name": it.name,
                "size": it.size,
                "created_at": it.created_at.to_rfc3339(),
            })
        })
        .collect();
    Json(Value::Array(items))
}

async fn upload_playout_media(
    State(st): State<AppState>,
    mut multipart: axum::extract::Multipart,
) -> Result<Json<Value>, UiError> {
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
    {
        if field.name() != Some("file") {
            continue;
        }
        let name = field
            .file_name()
            .map(|s| s.to_string())
            .ok_or_else(|| UiError::bad("file field requires a filename"))?;
        let pending = st.playout_media.begin_upload(&name).map_err(UiError::from)?;
        // Stream chunks straight to disk; never hold the whole file in memory.
        let written: Result<u64, UiError> = async {
            let mut file = tokio::fs::File::create(&pending.dest).await?;
            let mut size: u64 = 0;
            while let Some(chunk) = field
                .chunk()
                .await
                .map_err(|e| UiError::bad(e.to_string()))?
            {
                size += chunk.len() as u64;
                if size > MAX_MEDIA_UPLOAD_BYTES {
                    return Err(UiError::bad(format!(
                        "file too large (max {MAX_MEDIA_UPLOAD_BYTES} bytes)"
                    )));
                }
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            file.sync_all().await?;
            Ok(size)
        }
        .await;
        let size = match written {
            Ok(n) => n,
            Err(e) => {
                pending.abort();
                return Err(e);
            }
        };
        let media = st.playout_media.clone();
        let item = run_blocking(move || media.commit(pending, size))
            .await
            .map_err(UiError::from)?;
        return Ok(Json(json!({
            "id": item.id,
            "name": item.name,
            "size": item.size,
            "created_at": item.created_at.to_rfc3339(),
        })));
    }
    Err(UiError::bad("file field required"))
}

#[cfg(feature = "gst")]
#[derive(Debug, Deserialize)]
struct PlaybackCmdBody {
    /// `play`, `pause`, `resume`, `stop`, `next` or `jump`.
    cmd: String,
    /// Media library ids to play (for `play`).
    #[serde(default)]
    media: Vec<String>,
    /// Item to start at (`play`) or jump to (`jump`).
    #[serde(default)]
    index: usize,
    #[serde(default, rename = "loop")]
    looping: bool,
}

#[cfg(feature = "gst")]
async fn st2110_playback_list() -> Json<Value> {
    let v: Vec<Value> = roc_st2110::playback::senders()
        .into_iter()
        .map(|s| json!({ "sender": s, "status": roc_st2110::playback::status(s) }))
        .collect();
    Json(json!({ "senders": v }))
}

#[cfg(feature = "gst")]
async fn st2110_playback_get(Path(sender): Path<u32>) -> Result<Json<Value>, UiError> {
    let st = roc_st2110::playback::status(sender)
        .ok_or_else(|| UiError::not_found("not a running playback sender"))?;
    Ok(Json(json!({ "sender": sender, "status": st })))
}

#[cfg(feature = "gst")]
async fn st2110_playback_cmd(
    State(st): State<AppState>,
    Path(sender): Path<u32>,
    Json(body): Json<PlaybackCmdBody>,
) -> Result<Json<Value>, UiError> {
    let cmd = playback_cmd(&st, &body)?;
    roc_st2110::playback::command(sender, cmd).map_err(UiError::bad)?;
    // Let the player act before reporting.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let status = roc_st2110::playback::status(sender);
    if let Some(s) = &status {
        // Remember the playlist so it comes back after an engine restart.
        let playlist = match s.state {
            "stopped" => None,
            _ if s.items.is_empty() => None,
            state => Some(crate::ui::st2110::Playlist {
                media: s.items.iter().map(|i| i.id.clone()).collect(),
                index: s.index.unwrap_or(0),
                looping: s.looping,
                paused: state == "paused",
            }),
        };
        crate::ui::st2110::set_playlist(sender, playlist);
    }
    Ok(Json(json!({ "sender": sender, "status": status })))
}

/// `POST /api/st2110/modules/{id}/player` — a playback command (as for a
/// sender's player) to player module `id`; its playlist is kept in its config.
#[cfg(feature = "gst")]
async fn st2110_module_player(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<PlaybackCmdBody>,
) -> Result<Json<Value>, UiError> {
    let cmd = playback_cmd(&st, &body)?;
    roc_st2110::playback::command_module(&id, cmd).map_err(UiError::bad)?;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let keep = id.clone();
    tokio::task::spawn_blocking(move || crate::ui::st2110::keep_player_playlist(&keep))
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
        .map_err(UiError::bad)?;
    Ok(Json(json!({ "id": id, "status": roc_st2110::playback::status_module(&id) })))
}

#[cfg(feature = "gst")]
fn playback_cmd(st: &AppState, body: &PlaybackCmdBody) -> Result<roc_st2110::playback::Cmd, UiError> {
    use roc_st2110::playback::{Cmd, Item};
    Ok(match body.cmd.as_str() {
        "play" => {
            let mut items = Vec::new();
            for id in &body.media {
                let m = st.playout_media.get(id).ok_or_else(|| UiError::not_found(format!("media {id} not found")))?;
                let path = st.playout_media.path_for(id).ok_or_else(|| UiError::not_found(format!("media {id} not found")))?;
                items.push(Item { id: m.id.clone(), name: m.name.clone(), path });
            }
            if items.is_empty() {
                return Err(UiError::bad("play needs at least one media id"));
            }
            Cmd::Play { items, index: body.index, looping: body.looping }
        }
        "pause" => Cmd::Pause,
        "resume" => Cmd::Resume,
        "stop" => Cmd::Stop,
        "next" => Cmd::Next,
        "jump" => Cmd::Jump(body.index),
        other => return Err(UiError::bad(format!("unknown cmd `{other}`"))),
    })
}

async fn st2110_outputs(State(st): State<AppState>) -> Json<Value> {
    let orch = st.orch.clone();
    let v = tokio::task::spawn_blocking(move || crate::ui::st2110::outputs_json(&orch))
        .await
        .unwrap_or_else(|_| json!({ "outputs": [], "channels": [] }));
    Json(v)
}

#[derive(Debug, Deserialize)]
struct ChannelBody {
    name: Option<String>,
    /// ST 2110 input number.
    input: Option<u32>,
}

async fn st2110_channel_add(State(st): State<AppState>, Json(body): Json<ChannelBody>) -> Result<Json<Value>, UiError> {
    let name = body.name.filter(|n| !n.trim().is_empty()).ok_or_else(|| UiError::bad("name is required"))?;
    let input = body.input.ok_or_else(|| UiError::bad("input is required"))?;
    let (orch, ui) = (st.orch.clone(), st.ui.clone());
    let id = tokio::task::spawn_blocking(move || crate::ui::st2110::add_channel(&orch, &ui, &name, input))
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
        .map_err(UiError::bad)?;
    Ok(Json(json!({ "id": id })))
}

async fn st2110_channel_update(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<ChannelBody>,
) -> Result<Json<Value>, UiError> {
    let (orch, ui) = (st.orch.clone(), st.ui.clone());
    tokio::task::spawn_blocking(move || crate::ui::st2110::update_channel(&orch, &ui, id, body.name, body.input))
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
        .map_err(UiError::bad)?;
    Ok(Json(json!({ "id": id })))
}

#[derive(Debug, Deserialize)]
struct SrtPresetBody {
    /// Encode preset id, or null for the channel's encode preset.
    preset: Option<String>,
}

async fn st2110_channel_srt_preset(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<SrtPresetBody>,
) -> Result<Json<Value>, UiError> {
    let st2 = st.clone();
    run_blocking(move || {
        st2.orch.set_srt_preset(id, body.preset).map_err(UiError::from)?;
        snapshot::stream_json(st2.orch.as_ref(), st2.ui.as_ref(), id)
            .map(Json)
            .ok_or_else(|| UiError::not_found("channel not found"))
    })
    .await
}

async fn st2110_channel_remove(State(st): State<AppState>, Path(id): Path<u32>) -> Result<Json<Value>, UiError> {
    let (orch, ui) = (st.orch.clone(), st.ui.clone());
    tokio::task::spawn_blocking(move || crate::ui::st2110::remove_channel(&orch, &ui, id))
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
        .map_err(UiError::bad)?;
    Ok(Json(json!({ "removed": id })))
}

/// `GET /api/st2110/graph/layout` — node positions etc. of the graph view.
async fn st2110_graph_layout() -> Json<Value> {
    Json(crate::ui::st2110::graph_layout())
}

/// `PUT /api/st2110/graph/layout` — replace the graph view's layout.
async fn st2110_graph_layout_set(Json(body): Json<Value>) -> Result<Json<Value>, UiError> {
    tokio::task::spawn_blocking(move || crate::ui::st2110::set_graph_layout(body))
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
        .map(Json)
        .map_err(UiError::bad)
}

/// `GET /api/st2110/inputs/{device}` — what input `device` receives (SDP, legs).
async fn st2110_input(Path(device): Path<u32>) -> Result<Json<Value>, UiError> {
    crate::ui::st2110::input_json(device).map(Json).map_err(UiError::bad)
}

/// `GET /api/st2110/modules` — module kinds and running modules.
async fn st2110_modules() -> Json<Value> {
    Json(crate::ui::st2110::modules_json())
}

#[derive(Debug, Deserialize)]
struct ModuleBody {
    kind: Option<String>,
    id: Option<String>,
    #[serde(default)]
    config: Value,
}

/// `POST /api/st2110/modules` — `{kind, config, id?}`: start a module.
async fn st2110_module_add(Json(body): Json<ModuleBody>) -> Result<Json<Value>, UiError> {
    let kind = body.kind.ok_or_else(|| UiError::bad("`kind` is required"))?;
    let id = tokio::task::spawn_blocking(move || crate::ui::st2110::add_module(body.id.as_deref(), &kind, body.config))
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
        .map_err(UiError::bad)?;
    Ok(Json(json!({ "id": id })))
}

/// `PUT /api/st2110/modules/{id}` — `{config}`: reconfigure a module.
async fn st2110_module_update(Path(id): Path<String>, Json(body): Json<ModuleBody>) -> Result<Json<Value>, UiError> {
    tokio::task::spawn_blocking(move || crate::ui::st2110::update_module(&id, body.config))
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
        .map_err(UiError::bad)?;
    Ok(Json(json!({ "ok": true })))
}

/// `DELETE /api/st2110/modules/{id}` — stop and remove a module.
async fn st2110_module_remove(Path(id): Path<String>) -> Result<Json<Value>, UiError> {
    tokio::task::spawn_blocking(move || crate::ui::st2110::remove_module(&id))
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
        .map_err(UiError::bad)?;
    Ok(Json(json!({ "ok": true })))
}

/// `GET /api/st2110/mxl/flows` — every flow in the MXL domain.
async fn st2110_mxl_flows() -> Result<Json<Value>, UiError> {
    tokio::task::spawn_blocking(crate::ui::st2110::mxl_flows_json)
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
        .map(Json)
        .map_err(UiError::bad)
}

/// `GET /api/st2110/outputs/{device}/transport` — the output's senders: legs and SDP.
async fn st2110_output_transport(Path(device): Path<u32>) -> Result<Json<Value>, UiError> {
    crate::ui::st2110::output_transport_json(device).map(Json).map_err(UiError::bad)
}

/// `PATCH /api/st2110/outputs/{device}/transport` — set destinations (activates now).
async fn st2110_output_transport_set(
    Path(device): Path<u32>,
    Json(body): Json<crate::ui::st2110::TransportEdit>,
) -> Result<Json<Value>, UiError> {
    tokio::task::spawn_blocking(move || crate::ui::st2110::set_output_transport(device, body))
        .await
        .map_err(|e| UiError::bad(e.to_string()))?
        .map(Json)
        .map_err(UiError::bad)
}

#[derive(Debug, Deserialize)]
struct OutputSourceBody {
    /// `test`, `multiview`, `playback`, `channel:N`, `tc:N`, or null for the configured source.
    source: Option<String>,
}

async fn st2110_output_source(
    State(st): State<AppState>,
    Path(device): Path<u32>,
    Json(body): Json<OutputSourceBody>,
) -> Result<Json<Value>, UiError> {
    crate::ui::st2110::set_source(device, body.source).map_err(UiError::bad)?;
    let orch = st.orch.clone();
    let v = tokio::task::spawn_blocking(move || crate::ui::st2110::outputs_json(&orch))
        .await
        .unwrap_or(Value::Null);
    Ok(Json(v))
}

#[cfg(feature = "gst")]
#[derive(Debug, Deserialize)]
struct SenderFormatBody {
    /// `1080i50`, `1080p50`, … or null for the configured format.
    format: Option<String>,
}

#[cfg(feature = "gst")]
async fn st2110_sender_format(
    Path(device): Path<u32>,
    Json(body): Json<SenderFormatBody>,
) -> Result<Json<Value>, UiError> {
    let name = crate::ui::st2110::set_format(device, body.format.as_deref()).map_err(UiError::bad)?;
    Ok(Json(json!({ "device": device, "format": name })))
}

#[derive(Debug, Deserialize)]
struct OutputDelayBody {
    /// 0–10000; 0 = no delay.
    delay_ms: u64,
}

/// `PUT /api/st2110/outputs/{device}/delay` — delay an input-sourced output (audio follows).
async fn st2110_output_delay(
    Path(device): Path<u32>,
    Json(body): Json<OutputDelayBody>,
) -> Result<Json<Value>, UiError> {
    let ms = crate::ui::st2110::set_delay(device, body.delay_ms).map_err(UiError::bad)?;
    Ok(Json(json!({ "device": device, "delay_ms": ms })))
}

async fn delete_playout_media(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, UiError> {
    st.playout_media.delete(&id).map_err(UiError::from)?;
    Ok(Json(json!({ "status": "deleted" })))
}

async fn workflows_map(State(st): State<AppState>) -> Json<Value> {
    let mut m = serde_json::Map::new();
    for ch in st.orch.list_channels() {
        m.insert(
            ch.id.to_string(),
            json!({ "mode": st.ui.workflow_mode(ch.id) }),
        );
    }
    Json(Value::Object(m))
}

#[derive(Deserialize)]
struct WfBody {
    #[serde(default)]
    mode: Option<String>,
    // Legacy boolean fields — ignored if `mode` is set.
    #[serde(default)]
    pair: Option<bool>,
    #[serde(default)]
    tc: Option<bool>,
    #[serde(default)]
    commentator: Option<bool>,
}

async fn set_workflow_ui(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<WfBody>,
) -> Result<Json<Value>, UiError> {
    let prev = st.ui.workflow_mode(id);
    let requested = body
        .mode
        .clone()
        .or_else(|| {
            if body.tc == Some(true) {
                Some("tc".into())
            } else if body.commentator == Some(true) {
                Some("remote_commentator".into())
            } else if body.pair == Some(true) {
                Some("pair".into())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "pair".into());
    if requested == "remote_commentator" || body.commentator == Some(true) {
        return Err(UiError::bad(
            "remote commentator is not available yet — use Encode + Decode or TC Burn-In",
        ));
    }
    let mode = match requested.as_str() {
        "tc" => "tc",
        _ => "pair",
    };

    let st2 = st.clone();
    let hls = st.hls_dir.to_string_lossy().to_string();
    run_blocking(move || {
        if prev != mode {
            if prev == "tc" {
                let _ = tc::stop_tc(st2.orch.as_ref(), st2.ui.as_ref(), id);
            }
            if mode == "tc" {
                st2.ui.set_workflow_mode(id, mode);
                let _ = tc::start_tc(st2.orch.as_ref(), st2.ui.as_ref(), id, &hls);
            } else {
                st2.ui.set_workflow_mode(id, mode);
                if mode == "pair" && st2.ui.encode_wanted(id).unwrap_or(true) {
                    let _ = st2.orch.start_capture(id);
                }
            }
        } else {
            st2.ui.set_workflow_mode(id, mode);
        }
        Ok::<(), UiError>(())
    })
    .await?;

    Ok(Json(json!({ "id": id, "mode": st.ui.workflow_mode(id) })))
}

#[derive(Deserialize)]
struct TcLoopBody {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    udp_port: Option<u16>,
    #[serde(default)]
    fontsize: Option<u32>,
    #[serde(default)]
    opacity: Option<f64>,
    #[serde(default)]
    position: Option<String>,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
}

async fn get_tc_loop(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Json<Value>, UiError> {
    if st.orch.channel_config(id).is_err() {
        return Err(UiError::not_found("channel not found"));
    }
    let live = st.orch.tc_loop_snapshot(id);
    Ok(Json(tc::tc_json(st.orch.as_ref(), st.ui.as_ref(), id, live.as_ref())))
}

async fn put_tc_loop(
    State(st): State<AppState>,
    Path(id): Path<u32>,
    Json(body): Json<TcLoopBody>,
) -> Result<Json<Value>, UiError> {
    // Starting/stopping/updating the TC pipeline takes the GStreamer op lock.
    run_blocking(move || put_tc_loop_blocking(st, id, body)).await
}

fn put_tc_loop_blocking(st: AppState, id: u32, body: TcLoopBody) -> Result<Json<Value>, UiError> {
    if st.orch.channel_config(id).is_err() {
        return Err(UiError::not_found("channel not found"));
    }
    let mut meta = st.ui.tc(id);
    let prev_source = meta.source.clone();
    let prev_udp = meta.udp_port;
    if let Some(ref s) = body.source {
        meta.source = if s.eq_ignore_ascii_case("external") {
            "external".into()
        } else {
            "tod".into()
        };
    }
    if let Some(p) = body.udp_port {
        meta.udp_port = p;
    }
    if let Some(f) = body.fontsize {
        meta.fontsize = f.clamp(12, 200);
    }
    if let Some(o) = body.opacity {
        meta.opacity = o.clamp(0.15, 1.0);
    }
    // Freeform x/y take precedence; legacy position snaps set x/y.
    let mut xy_set = false;
    if let Some(x) = body.x {
        meta.x = x.clamp(0.0, 1.0);
        xy_set = true;
    }
    if let Some(y) = body.y {
        meta.y = y.clamp(0.0, 1.0);
        xy_set = true;
    }
    if let Some(p) = body.position {
        meta.position = match p.as_str() {
            "bottom_right" | "bottom_left" | "top_right" | "top_left" | "center" => p.clone(),
            _ => "top_left".into(),
        };
        if !xy_set {
            let (x, y) = roc_pipelines::TcLoopPosition::parse(&meta.position).default_xy();
            meta.x = x;
            meta.y = y;
        }
    }
    if xy_set {
        meta.position = roc_pipelines::TcLoopPosition::nearest(meta.x, meta.y)
            .as_str()
            .into();
    }

    let want = body.enabled.unwrap_or(meta.enabled);
    let was = meta.enabled;
    // Only actual source/UDP value changes need a full TC pipeline relaunch.
    let need_relaunch = (body.source.is_some() && meta.source != prev_source)
        || (body.udp_port.is_some() && meta.udp_port != prev_udp);
    meta.enabled = want;
    st.ui.set_tc(id, meta);

    let hls = st.hls_dir.to_string_lossy().to_string();
    // ST 2110: the timecode sender takes the new settings at once.
    if tc::st2110_input(st.orch.as_ref(), id).is_some() {
        let out = if want {
            tc::start_tc(st.orch.as_ref(), st.ui.as_ref(), id, &hls)
        } else {
            tc::stop_tc(st.orch.as_ref(), st.ui.as_ref(), id)
        };
        return Ok(Json(out.map_err(UiError::from)?));
    }
    let live_running = st
        .orch
        .tc_loop_snapshot(id)
        .as_ref()
        .map(|s| {
            matches!(
                s.status,
                roc_pipelines::TcLoopStatus::Running | roc_pipelines::TcLoopStatus::Restarting
            )
        })
        .unwrap_or(false);

    let out = if !want {
        if was || live_running {
            tc::stop_tc(st.orch.as_ref(), st.ui.as_ref(), id).map_err(UiError::from)?
        } else {
            tc::tc_info_json(id, &st.ui.tc(id), None)
        }
    } else if !live_running || need_relaunch {
        st.ui.set_workflow_mode(id, "tc");
        tc::start_tc(st.orch.as_ref(), st.ui.as_ref(), id, &hls).map_err(UiError::from)?
    } else {
        let m = st.ui.tc(id);
        let (x, y) = m.resolved_xy();
        let snap = st
            .orch
            .update_tc_overlay(
                id,
                m.fontsize,
                m.opacity,
                x,
                y,
                roc_pipelines::TcLoopPosition::nearest(x, y),
            )
            .map_err(UiError::from)?;
        tc::tc_info_json(id, &m, Some(&snap))
    };
    Ok(Json(out))
}

async fn thumb(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Response, UiError> {
    let dir = st.hls_dir.join(id.to_string());
    let bytes = read_complete_thumb(&dir).await.ok_or_else(|| UiError::not_found("thumb not found"))?;
    Ok((
        [(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")],
        bytes,
    )
        .into_response())
}

async fn thumb_playout(
    State(st): State<AppState>,
    Path(id): Path<u32>,
) -> Result<Response, UiError> {
    // ST 2110 TC: the timecode sender's own snapshot.
    if let Some(n) = tc::st2110_input(st.orch.as_ref(), id) {
        if let Some(o) = roc_st2110::tc_burn::output().filter(|o| o.input == n) {
            let path = st.hls_dir.join("st2110").join(format!("tx{}.jpg", o.sender));
            if let Ok(bytes) = tokio::fs::read(&path).await {
                return Ok((
                    [(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")],
                    bytes,
                )
                    .into_response());
            }
        }
        return Err(UiError::not_found("thumb not found"));
    }
    let dir = st.hls_dir.join("playout").join(id.to_string());
    let bytes = read_complete_thumb(&dir).await.ok_or_else(|| UiError::not_found("thumb not found"))?;
    Ok((
        [(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")],
        bytes,
    )
        .into_response())
}

/// Rolling JPEG thumbs, newest first. They rotate constantly (multifilesink
/// deletes the oldest as it writes the next), so any entry may vanish or still
/// be half written by the time it is read.
fn thumbs_newest_first(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let fixed = dir.join("thumb.jpg");
    if fixed.is_file() {
        return vec![fixed];
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(std::time::SystemTime, std::path::PathBuf)> = rd
        .flatten()
        .filter(|ent| {
            let n = ent.file_name();
            let n = n.to_string_lossy();
            n.starts_with("thumb") && n.ends_with(".jpg")
        })
        .filter_map(|ent| Some((ent.metadata().ok()?.modified().ok()?, ent.path())))
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|(_, p)| p).collect()
}

/// A whole JPEG: starts with SOI and ends with EOI.
fn jpeg_complete(b: &[u8]) -> bool {
    b.len() > 4 && b.starts_with(&[0xFF, 0xD8]) && b.ends_with(&[0xFF, 0xD9])
}

/// The newest thumb that is completely written. A torn (half-written) JPEG
/// renders as a partly black frame in the grid, and a vanished file was a 500.
async fn read_complete_thumb(dir: &std::path::Path) -> Option<Vec<u8>> {
    for _attempt in 0..2 {
        for path in thumbs_newest_first(dir) {
            if let Ok(bytes) = tokio::fs::read(&path).await {
                if jpeg_complete(&bytes) {
                    return Some(bytes);
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    None
}

pub struct UiError {
    status: StatusCode,
    message: String,
}

impl UiError {
    fn bad(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }
    fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: msg.into(),
        }
    }
}

impl From<anyhow::Error> for UiError {
    fn from(value: anyhow::Error) -> Self {
        let message = format!("{value:#}");
        let status = if message.contains("not found") {
            StatusCode::NOT_FOUND
        } else if message.contains("already") || message.contains("cannot") {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_REQUEST
        };
        Self { status, message }
    }
}

impl From<std::io::Error> for UiError {
    fn from(value: std::io::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: value.to_string(),
        }
    }
}

impl IntoResponse for UiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "error": self.message })),
        )
            .into_response()
    }
}
