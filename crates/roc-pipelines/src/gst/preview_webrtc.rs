//! On-demand WebRTC encode preview (sendonly) via `webrtcbin`.
//!
//! Video taps progressive tee valve `wpv_vv` (raw from `t`, not program encode).
//! On attach we spin up a dedicated H.264 encode (x264 zerolatency) at source
//! geometry so preview works with HEVC proxy without a second NVENC session.
//! Audio uses standing AAC valves `wpv_avN`.
//!
//! Lifecycle policy:
//! - **Close** → [`Self::park`] (valves `drop=true`, bin stays linked so card meters live)
//! - **Open** → always [`Self::dispose`] then [`Self::attach`] + [`Self::emit_offer`]
//!   (parked ICE/DTLS is unreliable with a new browser PeerConnection)
//! - **Capture/TC stop** → [`Self::dispose`]
//!
//! Never `mem::forget` orphan bins.

use anyhow::{anyhow, bail, Context, Result};
use gstreamer::prelude::*;
use gstreamer::{Bin, Element, GhostPad, Pad, Pipeline, Promise, State};
use gstreamer_sdp::SDPMessage;
use gstreamer_webrtc::{WebRTCSDPType, WebRTCSessionDescription};
use std::sync::mpsc;
use tracing::info;

use crate::preview_sig::{PreviewSignal, PreviewSignalTx};

pub struct WebRtcPreview {
    pub session_id: String,
    pub pair: u8,
    pub channel: u32,
    pub webrtc: Element,
    pub video_ghost: Pad,
    pub audio_ghost: Pad,
    pub branch: Bin,
    pub parked: bool,
}

impl WebRtcPreview {
    pub fn attach(
        pipeline: &Pipeline,
        channel: u32,
        pair: u8,
        signal_tx: PreviewSignalTx,
    ) -> Result<Self> {
        if pair > 3 {
            bail!("listen pair must be 0..=3");
        }
        if pipeline.by_name("wpv_vv").is_none() {
            bail!("wpv_vv missing — capture has no WebRTC video tap");
        }
        if pipeline.by_name(&format!("wpv_av{pair}")).is_none() {
            bail!("wpv_av{pair} missing — is MPEG-TS egress / AAC encode enabled?");
        }

        let session_id = uuid::Uuid::new_v4().to_string();
        let tag = format!("wpv{channel}p{pair}");

        // Dedicated preview encode from raw progressive frames at source size.
        // x264 avoids a second NVENC session when all 8 channels already use the GPU.
        // mtu=1200: rtph264pay's default 1400 + SRTP/UDP/IP overhead exceeds the
        // 1422-byte path MTU to VPN/tunnel clients; full-size video fragments were
        // silently dropped (audio fine, no frame ever assembled → black "Live").
        let desc = format!(
            "queue name=q_v_{tag} max-size-buffers=4 leaky=downstream ! \
             videoconvert ! video/x-raw,format=I420 ! \
             x264enc name=wpv_enc_{tag} tune=zerolatency speed-preset=ultrafast \
             bitrate=8000 key-int-max=50 bframes=0 ! \
             video/x-h264,stream-format=byte-stream,alignment=au,profile=baseline ! \
             h264parse config-interval=-1 ! \
             rtph264pay name=vpay_{tag} pt=96 mtu=1200 config-interval=-1 aggregate-mode=zero-latency ! \
             application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000 ! \
             webrtcbin name=webrtc_{tag} bundle-policy=max-bundle \
             queue name=q_a_{tag} max-size-buffers=4 leaky=downstream ! \
             aacparse ! avdec_aac ! audioconvert ! audioresample ! \
             audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved ! \
             opusenc bitrate=128000 ! \
             rtpopuspay name=apay_{tag} pt=97 ! \
             application/x-rtp,media=audio,encoding-name=OPUS,payload=97,clock-rate=48000 ! \
             webrtc_{tag}."
        );

        let branch = gstreamer::parse::launch(&desc)
            .context("parse webrtc preview")?
            .downcast::<Bin>()
            .map_err(|_| anyhow!("webrtc preview launch was not a Bin"))?;

        let webrtc = branch
            .by_name(&format!("webrtc_{tag}"))
            .ok_or_else(|| anyhow!("webrtcbin missing after parse"))?;
        let q_v = branch
            .by_name(&format!("q_v_{tag}"))
            .ok_or_else(|| anyhow!("q_v missing"))?;
        let q_a = branch
            .by_name(&format!("q_a_{tag}"))
            .ok_or_else(|| anyhow!("q_a missing"))?;

        let qv_sink = q_v.static_pad("sink").ok_or_else(|| anyhow!("q_v sink"))?;
        let qa_sink = q_a.static_pad("sink").ok_or_else(|| anyhow!("q_a sink"))?;
        let ghost_v = GhostPad::builder_with_target(&qv_sink)
            .context("ghost video sink")?
            .name(format!("vsink_{tag}"))
            .build();
        let ghost_a = GhostPad::builder_with_target(&qa_sink)
            .context("ghost audio sink")?
            .name(format!("asink_{tag}"))
            .build();
        ghost_v.set_active(true).context("activate video ghost")?;
        ghost_a.set_active(true).context("activate audio ghost")?;
        branch.add_pad(&ghost_v).context("add video ghost")?;
        branch.add_pad(&ghost_a).context("add audio ghost")?;

        pipeline
            .add(&branch)
            .context("add webrtc branch to capture pipeline")?;

        let video_ghost: Pad = ghost_v.upcast();
        let audio_ghost: Pad = ghost_a.upcast();

        if let Err(e) = wire_valve(pipeline, "wpv_vv", "wpv_vs", &video_ghost) {
            let _ = branch.set_state(State::Null);
            let _ = pipeline.remove(&branch);
            return Err(e).context("wire video valve");
        }
        if let Err(e) = wire_valve(
            pipeline,
            &format!("wpv_av{pair}"),
            &format!("wpv_as{pair}"),
            &audio_ghost,
        ) {
            let _ = restore_valve(pipeline, "wpv_vv", "wpv_vs", &video_ghost);
            let _ = branch.set_state(State::Null);
            let _ = pipeline.remove(&branch);
            return Err(e).context("wire audio valve");
        }

        {
            let tx = signal_tx.clone();
            webrtc.connect("on-ice-candidate", false, move |values| {
                let mline = values.get(1).and_then(|v| v.get::<u32>().ok()).unwrap_or(0);
                let cand = values
                    .get(2)
                    .and_then(|v| v.get::<String>().ok())
                    .unwrap_or_default();
                if cand.is_empty() {
                    return None;
                }
                if let Some(tx) = tx.lock().as_ref() {
                    let _ = tx.send(PreviewSignal::Ice {
                        channel,
                        candidate: cand,
                        sdp_mline_index: mline,
                    });
                }
                None
            });
        }

        if let Err(e) = branch.sync_state_with_parent().context("sync webrtc branch") {
            let _ = restore_valve(
                pipeline,
                &format!("wpv_av{pair}"),
                &format!("wpv_as{pair}"),
                &audio_ghost,
            );
            let _ = restore_valve(pipeline, "wpv_vv", "wpv_vs", &video_ghost);
            let _ = branch.set_state(State::Null);
            let _ = pipeline.remove(&branch);
            return Err(e);
        }

        let preview = Self {
            session_id,
            pair,
            channel,
            webrtc,
            video_ghost,
            audio_ghost,
            branch,
            parked: false,
        };
        // Offer is emitted by the caller *outside* `gst_op` so create-offer's
        // multi-second wait does not stall every other pipeline mutation.
        let _ = signal_tx;
        info!(
            channel,
            pair,
            session = %preview.session_id,
            "attached webrtc preview bin with dedicated H.264 encode (offer pending)"
        );
        Ok(preview)
    }

    /// Starve valves but keep the bin linked — safe for card meters.
    pub fn park(&mut self, pipeline: &Pipeline) {
        if self.parked {
            return;
        }
        if let Some(v) = pipeline.by_name(&format!("wpv_av{}", self.pair)) {
            v.set_property("drop", true);
        }
        if let Some(v) = pipeline.by_name("wpv_vv") {
            v.set_property("drop", true);
        }
        self.parked = true;
        info!(session = %self.session_id, "parked webrtc preview");
    }

    /// Hard teardown (capture/TC stop). Restores valves then Nulls the bin.
    pub fn dispose(self, pipeline: &Pipeline) {
        if let Some(v) = pipeline.by_name(&format!("wpv_av{}", self.pair)) {
            v.set_property("drop", true);
        }
        if let Some(v) = pipeline.by_name("wpv_vv") {
            v.set_property("drop", true);
        }
        let _ = restore_valve(
            pipeline,
            &format!("wpv_av{}", self.pair),
            &format!("wpv_as{}", self.pair),
            &self.audio_ghost,
        );
        let _ = restore_valve(pipeline, "wpv_vv", "wpv_vs", &self.video_ghost);
        let _ = self.branch.set_state(State::Null);
        let _ = pipeline.remove(&self.branch);
        info!(session = %self.session_id, "disposed webrtc preview");
    }

    pub fn set_remote_answer(&self, sdp_text: &str) -> Result<()> {
        let sdp = SDPMessage::parse_buffer(sdp_text.as_bytes()).context("parse answer SDP")?;
        let answer = WebRTCSessionDescription::new(WebRTCSDPType::Answer, sdp);
        let (tx, rx) = mpsc::channel::<Result<()>>();
        let promise = Promise::with_change_func(move |reply| {
            let res = reply
                .map_err(|e| anyhow!("set-remote-description: {e:?}"))
                .map(|_| ());
            let _ = tx.send(res);
        });
        self.webrtc
            .emit_by_name::<()>("set-remote-description", &[&answer, &promise]);
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .context("set-remote-description timeout")?
            .context("set-remote-description")?;
        info!(session = %self.session_id, "webrtc remote answer applied");
        Ok(())
    }

    pub fn add_ice_candidate(&self, sdp_mline_index: u32, candidate: &str) {
        self.webrtc
            .emit_by_name::<()>("add-ice-candidate", &[&sdp_mline_index, &candidate]);
    }

    /// Create and push the SDP offer (may block up to ~5s). Call outside `gst_op`.
    pub fn emit_offer(&self, pipeline: &Pipeline, signal_tx: PreviewSignalTx) -> Result<()> {
        let _ = pipeline;
        let vpay_name = format!("vpay_wpv{}p{}", self.channel, self.pair);
        if let Some(vpay) = self.branch.by_name(&vpay_name) {
            if let Some(src) = vpay.static_pad("src") {
                // Up to 2 s: on ST 2110 the live chain may just have started.
                for _ in 0..100 {
                    if let Some(caps) = src.current_caps() {
                        let s = caps.to_string();
                        if s.contains("packetization-mode") || s.contains("profile-level-id") {
                            break;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }

        let (offer_tx, offer_rx) = mpsc::channel::<Result<String>>();
        let promise = Promise::with_change_func({
            let webrtc = self.webrtc.clone();
            move |reply| {
                let res = (|| -> Result<String> {
                    let reply = reply
                        .map_err(|e| anyhow!("create-offer: {e:?}"))?
                        .ok_or_else(|| anyhow!("create-offer: empty reply"))?;
                    let offer = reply
                        .value("offer")
                        .context("offer field")?
                        .get::<WebRTCSessionDescription>()
                        .context("offer type")?;
                    webrtc.emit_by_name::<()>(
                        "set-local-description",
                        &[&offer, &None::<Promise>],
                    );
                    let mut sdp = offer.sdp().as_text().context("sdp text")?;
                    sdp = sdp.replace("a=sendrecv", "a=sendonly");
                    Ok(sdp)
                })();
                let _ = offer_tx.send(res);
            }
        });
        self.webrtc
            .emit_by_name::<()>("create-offer", &[&None::<gstreamer::Structure>, &promise]);
        let sdp = offer_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .context("create-offer timeout")?
            .context("create-offer")?;
        if !sdp.contains("m=video") || !sdp.contains("m=audio") {
            bail!("webrtc offer missing media lines (sdp_len={})", sdp.len());
        }
        if let Some(tx) = signal_tx.lock().as_ref() {
            let _ = tx.send(PreviewSignal::Offer {
                channel: self.channel,
                sdp,
            });
        }
        Ok(())
    }
}

fn wire_valve(pipeline: &Pipeline, valve_name: &str, sink_name: &str, ghost: &Pad) -> Result<()> {
    let valve = pipeline
        .by_name(valve_name)
        .ok_or_else(|| anyhow!("{valve_name} missing"))?;
    let fakesink = pipeline
        .by_name(sink_name)
        .ok_or_else(|| anyhow!("{sink_name} missing"))?;
    valve.set_property("drop", true);
    let src = valve
        .static_pad("src")
        .ok_or_else(|| anyhow!("{valve_name} src"))?;
    if let Some(peer) = src.peer() {
        let _ = src.unlink(&peer);
    }
    let _ = fakesink.set_state(State::Ready);
    src.link(ghost)
        .with_context(|| format!("link {valve_name} → preview"))?;
    valve.set_property("drop", false);
    Ok(())
}

fn restore_valve(
    pipeline: &Pipeline,
    valve_name: &str,
    sink_name: &str,
    ghost: &Pad,
) -> Result<()> {
    let valve = pipeline
        .by_name(valve_name)
        .ok_or_else(|| anyhow!("{valve_name} missing"))?;
    let fakesink = pipeline
        .by_name(sink_name)
        .ok_or_else(|| anyhow!("{sink_name} missing"))?;
    valve.set_property("drop", true);
    let src = valve
        .static_pad("src")
        .ok_or_else(|| anyhow!("{valve_name} src"))?;
    if let Some(peer) = src.peer() {
        if peer == *ghost {
            let _ = src.unlink(ghost);
        }
    }
    let sink = fakesink
        .static_pad("sink")
        .ok_or_else(|| anyhow!("{sink_name} sink"))?;
    if src.peer().is_none() {
        src.link(&sink)
            .with_context(|| format!("relink {valve_name} → {sink_name}"))?;
    }
    let _ = fakesink.sync_state_with_parent();
    Ok(())
}
