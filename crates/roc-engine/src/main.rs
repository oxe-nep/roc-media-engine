//! roc-media-engine control plane: HTTP/WS UI API + GStreamer orchestrator.

mod api;
mod gst_task;
mod orchestrator;
mod ui;
mod workflows;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use tracing_subscriber::EnvFilter;

use roc_config::Config;
use roc_pipelines::create_backend;

use crate::orchestrator::Orchestrator;
use crate::ui::state::UiState;

#[derive(Debug, Parser)]
#[command(name = "roc-media-engine", about = "ROC in-process media engine (GStreamer)")]
struct Args {
    /// Path to YAML config
    #[arg(long, env = "ROC_MEDIA_CONFIG", default_value = "config.yaml")]
    config: PathBuf,

    /// Override bind address (e.g. 0.0.0.0:8090)
    #[arg(long, env = "ROC_MEDIA_BIND")]
    bind: Option<String>,

    /// Write example config.yaml and exit
    #[arg(long)]
    write_example_config: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse();

    if args.write_example_config {
        let example = Config::example();
        let yaml = serde_yaml::to_string(&example)?;
        std::fs::write(&args.config, yaml)
            .with_context(|| format!("write {}", args.config.display()))?;
        println!("wrote example config to {}", args.config.display());
        return Ok(());
    }

    let mut cfg = if args.config.exists() {
        Config::load(&args.config)?
    } else {
        tracing::warn!(
            path = %args.config.display(),
            "config missing — using built-in example (8 channels)"
        );
        Config::example()
    };

    if let Some(bind) = args.bind {
        cfg.bind = bind;
    }

    // Fail fast, before any pipeline starts.
    let addr: SocketAddr = cfg.bind.parse().context("parse bind address")?;
    if !addr.ip().is_loopback() && !ui::api_key_configured() {
        let allow = std::env::var("ROC_MEDIA_ALLOW_NO_AUTH")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        if allow {
            tracing::warn!(%addr, "API_KEY not set and bound to a non-loopback address — API is UNAUTHENTICATED (ROC_MEDIA_ALLOW_NO_AUTH)");
        } else {
            anyhow::bail!(
                "refusing to listen on {addr} without API_KEY; set API_KEY, bind to 127.0.0.1, \
                 or set ROC_MEDIA_ALLOW_NO_AUTH=1 to override"
            );
        }
    }

    if let Ok(hls) = std::env::var("ROC_MEDIA_HLS_DIR") {
        if !hls.trim().is_empty() {
            cfg.hls_dir = PathBuf::from(hls);
        }
    }
    if let Ok(host) = std::env::var("ROC_MEDIA_PUBLIC_HOST") {
        if !host.trim().is_empty() {
            cfg.public_host = host;
        }
    }

    // GST preview writes under ROC_MEDIA_HLS_DIR (see capture.rs).
    std::env::set_var(
        "ROC_MEDIA_HLS_DIR",
        cfg.hls_dir.to_string_lossy().as_ref(),
    );

    std::fs::create_dir_all(&cfg.recordings_dir)?;
    std::fs::create_dir_all(&cfg.preview_dir)?;
    std::fs::create_dir_all(&cfg.hls_dir)?;

    let data_dir = args
        .config
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let backend = create_backend(&cfg);
    let orch = Arc::new(Orchestrator::new(
        cfg.clone(),
        backend,
        args.config.clone(),
    )?);
    let ui = Arc::new(UiState::load(
        &data_dir,
        cfg.public_host.clone(),
        cfg.recordings_dir.clone(),
    ));
    for ch in &cfg.channels {
        ui.ensure_channel(ch.id, &ch.name);
    }
    ui.persist();

    ui::spawn_encode_autostart(orch.clone(), ui.clone());
    ui::spawn_tc_autostart(orch.clone(), ui.clone(), cfg.hls_dir.clone());
    ui::spawn_schedule_ticker(orch.clone(), ui.clone());
    ui::spawn_signal_watch(orch.clone());

    // ST 2110 hosts: NMOS node (IS-04/IS-05) so TFC can route to our receivers.
    // A failure here must not take the engine down.
    let _nmos = match cfg.nmos.clone() {
        Some(n) => match roc_nmos::start(n, &data_dir).await {
            Ok(node) => Some(node),
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "NMOS node failed to start");
                None
            }
        },
        None => None,
    };

    // ST 2110 receive path (DPDK): follows the NMOS receivers' active routes.
    let mut extra = axum::Router::new();
    if let (Some(node), Some(nmos_cfg), Some(st)) = (&_nmos, cfg.nmos.clone(), cfg.st2110.clone()) {
        // Sources and formats the UI set for the outputs.
        ui::st2110::init(node.clone(), &data_dir);
        let svc = roc_st2110::start(node.clone(), nmos_cfg, st, cfg.hls_dir.clone()).await;
        // The ST 2110 timecode output follows the channels' TC settings.
        {
            let (o, u) = (orch.clone(), ui.clone());
            let _ = tokio::task::spawn_blocking(move || ui::tc::restore_st2110(&o, &u)).await;
        }
        // Multiviewer UMD / REC tally from the channels on `ST 2110 (N)`.
        // The UMD shows the name set in the UI (else the channel's name).
        let o = orch.clone();
        let u = ui.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_millis(500));
            loop {
                every.tick().await;
                let t: std::collections::HashMap<u32, roc_st2110::multiview::Tally> = o
                    .list_channel_meters()
                    .into_iter()
                    .filter_map(|c| {
                        let n = roc_pipelines::st2110_input_number(&o.channel_config(c.id).ok()?.device)?;
                        let ui_name = u.rec_meta(c.id).name;
                        let name = if ui_name.trim().is_empty() { c.name.clone() } else { ui_name };
                        Some((n, roc_st2110::multiview::Tally { name: Some(name), recording: c.recording }))
                    })
                    .collect();
                roc_st2110::multiview::set_tallies(t);
            }
        });
        {
            let svc = svc.clone();
            ui::metrics::set_st2110_source(move || svc.status_json());
        }
        // ST 2110 mezz REC (DNxHD / ProRes) records from the receive path.
        roc_pipelines::set_st2110_mezz_recorder(roc_st2110::recorder::start_mezz);
        // Live ST 2110 mezz recordings: start timecode, repeated frames, audio gaps.
        extra = extra.route(
            "/api/st2110/recorders",
            axum::routing::get(|| async { axum::Json(roc_st2110::recorder::status_json()) }),
        );
        extra = extra.route(
            "/api/st2110",
            axum::routing::get(move || {
                let svc = svc.clone();
                async move { axum::Json(svc.status_json()) }
            }),
        );
    } else if cfg.st2110.is_some() {
        tracing::error!("st2110 is configured but the NMOS node is not running; receive path disabled");
    }

    let app = ui::router(orch, ui, cfg.hls_dir.clone(), data_dir.clone(), extra);
    tracing::info!(%addr, hls = %cfg.hls_dir.display(), "roc-media-engine listening (UI cutover)");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
