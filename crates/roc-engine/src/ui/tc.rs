//! TC burn-in API helpers (release pair, build launch opts, JSON).

use anyhow::{bail, Context, Result};
use roc_pipelines::{
    TcLoopLaunchOpts, TcLoopPosition, TcLoopSnapshot, TcLoopSource, TcLoopStatus,
};
use serde_json::{json, Value};

use crate::orchestrator::Orchestrator;
use crate::ui::state::{TcMeta, UiState};

pub fn effective_udp_port(meta: &TcMeta, id: u32) -> u16 {
    meta.effective_udp_port(id)
}

pub fn tc_info_json(id: u32, meta: &TcMeta, live: Option<&TcLoopSnapshot>) -> Value {
    let udp = effective_udp_port(meta, id);
    let (x, y) = meta.resolved_xy();
    if let Some(s) = live {
        return json!({
            "id": id,
            "enabled": s.enabled,
            "status": match s.status {
                TcLoopStatus::Off => "off",
                TcLoopStatus::Running => "running",
                TcLoopStatus::Restarting => "restarting",
                TcLoopStatus::Error => "error",
            },
            "source": s.source.as_str(),
            "udp_port": s.udp_port,
            "fontsize": s.fontsize,
            "opacity": s.opacity,
            "position": s.position.as_str(),
            "x": s.x,
            "y": s.y,
            "error": s.error,
            "timecode": s.timecode,
            "format": s.format,
            "mode": s.mode,
        });
    }
    json!({
        "id": id,
        "enabled": meta.enabled,
        "status": if meta.enabled { "error" } else { "off" },
        "source": meta.source,
        "udp_port": udp,
        "fontsize": meta.fontsize,
        "opacity": meta.opacity,
        "position": meta.position,
        "x": x,
        "y": y,
        "error": if meta.enabled { Value::String("TC not running".into()) } else { Value::Null },
        "timecode": Value::Null,
        "format": Value::Null,
        "mode": Value::Null,
    })
}

/// Stop encode / playout / SRT so DeckLink can be claimed by TC.
pub fn release_channel_pair(orch: &Orchestrator, ui: &UiState, id: u32) {
    let client_id = format!("decode-{id}");
    let _ = orch.stop_tc_loop(id);
    let _ = orch.stop_srt(id);
    let _ = orch.stop_proxy_recording(id);
    let _ = orch.stop_hq_recording(id);
    ui.mark_recording_stopped_role(id, roc_pipelines::RecordingRole::Proxy);
    ui.mark_recording_stopped_role(id, roc_pipelines::RecordingRole::Hq);
    let _ = orch.stop_capture(id);
    let _ = orch.stop_playout(&client_id);
    // Brief DeckLink settle (Go uses 3s; keep shorter for UX).
    std::thread::sleep(std::time::Duration::from_millis(800));
}

pub fn build_launch_opts(
    orch: &Orchestrator,
    id: u32,
    meta: &TcMeta,
    hls_dir: Option<String>,
) -> Result<TcLoopLaunchOpts> {
    let ch = orch
        .channel_config(id)
        .with_context(|| format!("encode channel {id} not in config"))?;
    let client_id = format!("decode-{id}");
    let play = orch
        .playout_config(&client_id)
        .with_context(|| format!("playout {client_id} not in config"))?;

    let snap = orch.list_channels().into_iter().find(|c| c.id == id);

    if ch.device.trim().is_empty() {
        bail!("encode channel {id} has no DeckLink device");
    }
    if play.device.trim().is_empty() {
        bail!("decode {id} has no DeckLink device");
    }

    // Without card status: live probe so OUT/SRT match the actual IN (locked_mode is cleared when
    // encode stops for exclusive TC). Fall back to last lock / config / 1080p50
    // (facility default — 1080i50 fallback previously left OUT black on p50 routers
    // when DeckLink IP probe timed out).
    // Card status (DeckLink SDK) gives the wire format without opening the
    // input; a dark input starts in 1080p50 and the TC loop follows the card
    // once a source is routed.
    let card = roc_pipelines::card_status_for_device(&ch.device);
    let input_mode = if let Some(st) = card {
        match st.detected_mode.filter(|_| st.locked) {
            Some(mode) => {
                tracing::info!(channel = id, mode, "TC: card reports input format");
                mode.to_string()
            }
            None => {
                tracing::info!(
                    channel = id,
                    "TC: card reports no input signal — starting in 1080p50 until a source is routed"
                );
                "1080p50".to_string()
            }
        }
    } else {
        match roc_pipelines::probe_input_format(&ch.device, 4000) {
            Ok(fmt) => {
                tracing::info!(
                    channel = id,
                    mode = %fmt.mode,
                    format = %fmt.summary(),
                    "TC probed input format"
                );
                fmt.mode
            }
            Err(err) => {
                let fallback = snap
                    .as_ref()
                    .and_then(|s| s.locked_mode.clone())
                    .filter(|m| !m.is_empty() && m != "auto")
                    // Stale i50 lock after a failed probe is worse than facility p50.
                    .filter(|m| m != "1080i50")
                    .or_else(|| {
                        ch.mode
                            .clone()
                            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("auto"))
                    })
                    .unwrap_or_else(|| "1080p50".into());
                tracing::warn!(
                    channel = id,
                    error = %err,
                    mode = %fallback,
                    "TC input probe failed — using fallback mode"
                );
                fallback
            }
        }
    };

    // OUT must match IN (1080i in → 1080i DeckLink + SRT).
    let output_mode = input_mode.clone();

    let preset_id = snap
        .as_ref()
        .map(|s| s.encode_preset.as_str())
        .or(ch.encode_preset.as_deref())
        .unwrap_or("");
    let preset = orch
        .list_presets()
        .into_iter()
        .find(|(pid, _)| !preset_id.is_empty() && pid == preset_id)
        .or_else(|| orch.list_presets().into_iter().next())
        .map(|(_, p)| p)
        .context("no encode/proxy preset configured")?;

    let (x, y) = meta.resolved_xy();
    Ok(TcLoopLaunchOpts {
        input_device: ch.device.clone(),
        output_device: play.device.clone(),
        input_mode,
        output_mode,
        source: TcLoopSource::parse(&meta.source),
        udp_port: effective_udp_port(meta, id),
        fontsize: meta.fontsize.clamp(12, 200),
        opacity: meta.opacity.clamp(0.15, 1.0),
        position: TcLoopPosition::nearest(x, y),
        x,
        y,
        preset,
        hls_dir,
    })
}

/// ST 2110 input number of channel `id`, if it is an ST 2110 channel.
pub fn st2110_input(orch: &Orchestrator, id: u32) -> Option<u32> {
    roc_pipelines::st2110_input_number(&orch.channel_config(id).ok()?.device)
}

/// UDP port for external TC, when the channel's TC source is `external`.
fn st2110_external(meta: &TcMeta, id: u32) -> Option<u16> {
    (meta.source == "external").then(|| effective_udp_port(meta, id))
}

fn st2110_style(meta: &TcMeta) -> roc_st2110::tc_burn::TcStyle {
    let (x, y) = meta.resolved_xy();
    roc_st2110::tc_burn::TcStyle {
        x: x as f32,
        y: y as f32,
        // `fontsize` is in points (DeckLink burn-in uses Pango): ~4/3 px.
        px: meta.fontsize as f32 * 4.0 / 3.0,
        opacity: meta.opacity as f32,
    }
}

/// ST 2110 channel: the timecode goes out on the ST 2110 timecode sender
/// (there is one: starting TC on a channel moves it there). The channel's
/// encode / recording keep running.
fn apply_st2110(orch: &Orchestrator, ui: &UiState, id: u32, n: u32, enabled: bool) -> Value {
    let mut meta = ui.tc(id);
    meta.enabled = enabled;
    ui.set_tc(id, meta.clone());
    let current = roc_st2110::tc_burn::control();
    if enabled {
        for c in orch.list_channel_meters() {
            if c.id != id && st2110_input(orch, c.id).is_some() {
                let mut other = ui.tc(c.id);
                if other.enabled {
                    other.enabled = false;
                    ui.set_tc(c.id, other);
                }
            }
        }
        roc_st2110::tc_burn::set_control(roc_st2110::tc_burn::TcControl {
            input: Some(n),
            enabled: true,
            style: st2110_style(&meta),
            external_udp: st2110_external(&meta, id),
        });
    } else if current.input.is_none_or(|i| i == n) {
        // Off: the output keeps playing this input, clean.
        roc_st2110::tc_burn::set_control(roc_st2110::tc_burn::TcControl {
            input: Some(n),
            enabled: false,
            style: st2110_style(&meta),
            external_udp: None,
        });
    }
    tc_st2110_json(id, &meta, n)
}

/// TC state of an ST 2110 channel, in the same shape as [`tc_info_json`].
pub fn tc_st2110_json(id: u32, meta: &TcMeta, n: u32) -> Value {
    let any = roc_st2110::tc_burn::output();
    let sending = any.is_some();
    let out = any.filter(|o| o.input == n);
    let live = out.as_ref().is_some_and(|o| o.enabled);
    let (x, y) = meta.resolved_xy();
    // Moving to another input or format restarts the sender for a moment.
    let status = match (meta.enabled, live, sending) {
        (false, _, _) => "off",
        (true, true, _) => "running",
        (true, false, true) => "restarting",
        (true, false, false) => "error",
    };
    let error = if meta.enabled && !sending {
        Some("the ST 2110 timecode sender is not running (activate it in the controller)".to_string())
    } else {
        out.as_ref().and_then(|o| o.error.clone())
    };
    json!({
        "id": id,
        "enabled": meta.enabled,
        "status": status,
        "source": meta.source,
        "udp_port": effective_udp_port(meta, id),
        "fontsize": meta.fontsize,
        "opacity": meta.opacity,
        "position": meta.position,
        "x": x,
        "y": y,
        "error": error,
        "timecode": out.as_ref().and_then(|o| o.timecode.clone()),
        "format": out.as_ref().map(|o| o.format.clone()),
        "mode": out.as_ref().and_then(|o| o.format.split_whitespace().next().map(str::to_string)),
        "st2110_sender": out.as_ref().map(|o| o.sender),
    })
}

/// TC state for the UI, DeckLink or ST 2110.
pub fn tc_json(orch: &Orchestrator, ui: &UiState, id: u32, live: Option<&TcLoopSnapshot>) -> Value {
    let meta = ui.tc(id);
    match st2110_input(orch, id) {
        Some(n) => tc_st2110_json(id, &meta, n),
        None => tc_info_json(id, &meta, live),
    }
}

/// At start-up: point the ST 2110 timecode output at the channel whose TC is
/// on (or leave it clean on its configured input).
pub fn restore_st2110(orch: &Orchestrator, ui: &UiState) {
    let on = orch
        .list_channel_meters()
        .into_iter()
        .filter_map(|c| Some((c.id, st2110_input(orch, c.id)?)))
        .find(|(id, _)| ui.tc(*id).enabled);
    match on {
        Some((id, n)) => {
            let meta = ui.tc(id);
            roc_st2110::tc_burn::set_control(roc_st2110::tc_burn::TcControl {
                input: Some(n),
                enabled: true,
                style: st2110_style(&meta),
                external_udp: st2110_external(&meta, id),
            });
        }
        None => roc_st2110::tc_burn::set_control(roc_st2110::tc_burn::TcControl {
            input: None,
            enabled: false,
            style: Default::default(),
            external_udp: None,
        }),
    }
}

pub fn start_tc(orch: &Orchestrator, ui: &UiState, id: u32, hls_base: &str) -> Result<Value> {
    if let Some(n) = st2110_input(orch, id) {
        ui.set_workflow_mode(id, "tc");
        return Ok(apply_st2110(orch, ui, id, n, true));
    }
    release_channel_pair(orch, ui, id);
    let mut meta = ui.tc(id);
    meta.enabled = true;
    ui.set_tc(id, meta.clone());
    ui.set_workflow_mode(id, "tc");

    let dir = format!("{hls_base}/playout/{id}");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for ent in rd.flatten() {
            let name = ent.file_name();
            let n = name.to_string_lossy();
            if n.ends_with(".m3u8")
                || n.ends_with(".ts")
                || n.starts_with("thumb")
                || n.starts_with("pv")
            {
                let _ = std::fs::remove_file(ent.path());
            }
        }
    }

    let opts = build_launch_opts(orch, id, &meta, Some(dir))?;
    match orch.start_tc_loop(id, opts) {
        Ok(snap) => Ok(tc_info_json(id, &meta, Some(&snap))),
        Err(e) => {
            let failed = meta.clone();
            // Keep enabled=true so UI shows error state until STOP.
            ui.set_tc(id, failed.clone());
            Ok(json!({
                "id": id,
                "enabled": true,
                "status": "error",
                "source": failed.source,
                "udp_port": effective_udp_port(&failed, id),
                "fontsize": failed.fontsize,
                "opacity": failed.opacity,
                "position": failed.position,
                "error": e.to_string(),
                "timecode": Value::Null,
            }))
        }
    }
}

pub fn stop_tc(orch: &Orchestrator, ui: &UiState, id: u32) -> Result<Value> {
    if let Some(n) = st2110_input(orch, id) {
        return Ok(apply_st2110(orch, ui, id, n, false));
    }
    let _ = orch.stop_tc_loop(id);
    let mut meta = ui.tc(id);
    meta.enabled = false;
    ui.set_tc(id, meta.clone());
    Ok(tc_info_json(id, &meta, None))
}
