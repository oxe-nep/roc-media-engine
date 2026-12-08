//! Receive path → GStreamer.
//!
//! Frames and audio chunks are pushed into the `appsrc`s of the channel graph
//! for `ST 2110 (N)` (registered by roc-pipelines when the graph is PLAYING),
//! timestamped from their RTP (PTP) time — see [`crate::clock`]. Video frames
//! also feed a small 1 fps JPEG snapshot pipeline (diagnostics, independent of
//! any channel).

use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSrc;

use crate::assembler::Frame;
use crate::clock::{media_age_ns, pts_ns};
use crate::format::VideoFormat;
use crate::stream::{AudioSink, FrameSink};

/// Audio chunk duration (240 frames @ 48 kHz).
const CHUNK_NS: u64 = 5_000_000;

fn watch_bus(pipeline: &gst::Pipeline, device: u32, what: &'static str) -> Result<()> {
    let bus = pipeline.bus().ok_or_else(|| anyhow!("pipeline has no bus"))?;
    bus.set_sync_handler(move |_, msg| {
        match msg.view() {
            gst::MessageView::Error(e) => tracing::error!(
                device,
                what,
                src = ?e.src().map(|s| s.path_string()),
                error = %e.error(),
                debug = ?e.debug(),
                "ST 2110 pipeline error"
            ),
            gst::MessageView::Warning(w) => tracing::warn!(device, what, error = %w.error(), "ST 2110 pipeline warning"),
            _ => {}
        }
        gst::BusSyncReply::Drop
    });
    Ok(())
}

/// Push `buf` into the channel graph's `appsrc` at the PTS for a unit
/// captured `age` ago. `Ok(false)` if the graph is not running yet.
fn push_timed(feed: &AppSrc, mut buf: gst::Buffer, age: Option<i64>, duration_ns: u64) -> Result<bool, gst::FlowError> {
    let Some(running) = feed.current_running_time() else {
        return Ok(false);
    };
    {
        let b = buf.get_mut().expect("fresh buffer is writable");
        b.set_pts(gst::ClockTime::from_nseconds(pts_ns(running.nseconds(), age)));
        b.set_duration(gst::ClockTime::from_nseconds(duration_ns));
    }
    feed.push_buffer(buf).map(|_| true)
}

/// The channel graph's input for one essence, re-resolved on every push so a
/// channel relaunch (new appsrc) is followed at once.
struct Feed {
    current: Option<AppSrc>,
    /// The current appsrc's caps accept our buffers.
    caps_ok: bool,
}

impl Feed {
    fn new() -> Self {
        Feed { current: None, caps_ok: false }
    }

    /// Current appsrc if it accepts `caps`. Logs when that changes.
    fn get(&mut self, device: u32, what: &str, latest: Option<AppSrc>, caps: &gst::Caps) -> Option<AppSrc> {
        if latest != self.current {
            self.caps_ok = latest
                .as_ref()
                .and_then(|a| a.caps())
                .is_some_and(|c| c.can_intersect(caps));
            match &latest {
                Some(_) if self.caps_ok => tracing::info!(device, what, "ST 2110: feeding channel graph"),
                Some(a) => tracing::info!(
                    device,
                    what,
                    graph = ?a.caps().map(|c| c.to_string()),
                    wire = %caps,
                    "ST 2110: channel graph has another format; waiting for it to follow"
                ),
                None if self.current.is_some() => tracing::info!(device, what, "ST 2110: channel graph gone"),
                None => {}
            }
            self.current = latest;
        }
        self.current.clone().filter(|_| self.caps_ok)
    }
}

pub(crate) struct Snapshot {
    pipeline: gst::Pipeline,
    appsrc: AppSrc,
    last: Option<Instant>,
}

pub struct GstSink {
    device: u32,
    caps: gst::Caps,
    frame_ns: u64,
    feed: Feed,
    snapshot: Option<Snapshot>,
    unaligned_logged: bool,
    push_errors: u64,
}

impl GstSink {
    pub fn new(device: u32, fmt: &VideoFormat, snapshot: Option<&Path>) -> Result<Self> {
        gst::init().context("gstreamer::init")?;
        let caps_str = fmt.caps();
        let caps = gst::Caps::from_str(&caps_str).map_err(|e| anyhow!("caps {caps_str}: {e}"))?;
        let snapshot = match snapshot {
            Some(path) => Some(Self::snapshot_pipeline(device, &caps_str, path)?),
            None => None,
        };
        tracing::info!(device, caps = %caps_str, "ST 2110: video sink ready");
        Ok(GstSink {
            device,
            caps,
            frame_ns: fmt.frame_ns(),
            feed: Feed::new(),
            snapshot,
            unaligned_logged: false,
            push_errors: 0,
        })
    }

    pub(crate) fn snapshot_pipeline(device: u32, caps: &str, path: &Path) -> Result<Snapshot> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let desc = format!(
            "appsrc name=src is-live=true format=time do-timestamp=true block=false max-buffers=2 \
             leaky-type=downstream caps=\"{caps}\" ! videoconvert ! videoscale ! \
             video/x-raw,width=640,height=360 ! jpegenc quality=85 ! \
             multifilesink location=\"{}\" sync=false async=false post-messages=false",
            path.display()
        );
        let pipeline = gst::parse::launch(&desc)
            .with_context(|| format!("parse snapshot pipeline: {desc}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("snapshot is not a pipeline"))?;
        let appsrc = pipeline
            .by_name("src")
            .and_then(|e| e.downcast::<AppSrc>().ok())
            .ok_or_else(|| anyhow!("snapshot appsrc missing"))?;
        watch_bus(&pipeline, device, "snapshot")?;
        pipeline.set_state(gst::State::Playing).context("snapshot → PLAYING")?;
        Ok(Snapshot { pipeline, appsrc, last: None })
    }
}

/// 1 fps JPEG of what a video sender sends (its source's newest frame).
pub struct TxSnapshot {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    pipeline: gst::Pipeline,
}

struct FrameMem(crate::tx::FrameRef);

impl AsRef<[u8]> for FrameMem {
    fn as_ref(&self) -> &[u8] {
        (*self.0).as_ref()
    }
}

impl TxSnapshot {
    pub fn start(device: u32, fmt: &VideoFormat, queue: crate::tx::FrameQueue, path: &Path) -> Result<Self> {
        gst::init().context("gstreamer::init")?;
        let s = GstSink::snapshot_pipeline(device, &fmt.caps(), path)?;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let st = stop.clone();
        let appsrc = s.appsrc.clone();
        let need = fmt.frame_bytes();
        let thread = std::thread::Builder::new()
            .name("st2110-txsnap".into())
            .spawn(move || {
                while !st.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Some(f) = queue.latest() {
                        if (*f).as_ref().len() >= need {
                            let _ = appsrc.push_buffer(gst::Buffer::from_slice(FrameMem(f)));
                        }
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
            .context("spawn sender snapshot thread")?;
        Ok(TxSnapshot { stop, thread: Some(thread), pipeline: s.pipeline })
    }
}

impl Drop for TxSnapshot {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl FrameSink for GstSink {
    fn frame(&mut self, frame: Frame) {
        let age = media_age_ns(frame.rtp_ts, 90_000);
        if age.is_none() && !self.unaligned_logged {
            self.unaligned_logged = true;
            tracing::warn!(
                device = self.device,
                "ST 2110 video timestamps are not PTP-aligned; using arrival time (A/V sync not guaranteed)"
            );
        }
        let buf = match frame.buf {
            crate::pool::FrameData::Owned(b) => gst::Buffer::from_mut_slice(b),
            crate::pool::FrameData::Shared(a) => gst::Buffer::from_slice(crate::pool::SharedFrame(a)),
        };

        if let Some(s) = &mut self.snapshot {
            if s.last.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                s.last = Some(Instant::now());
                // Shallow copy: shares the frame memory, own metadata.
                let _ = s.appsrc.push_buffer(buf.copy());
            }
        }

        let latest = roc_pipelines::gst::st2110_video_feed(self.device);
        let Some(feed) = self.feed.get(self.device, "video", latest, &self.caps) else {
            return;
        };
        if let Err(e) = push_timed(&feed, buf, age, self.frame_ns) {
            self.push_errors += 1;
            if self.push_errors == 1 || self.push_errors % 1000 == 0 {
                tracing::debug!(device = self.device, error = ?e, count = self.push_errors, "ST 2110: video push refused");
            }
        }
    }
}

impl Drop for GstSink {
    fn drop(&mut self) {
        if let Some(s) = &self.snapshot {
            let _ = s.appsrc.end_of_stream();
            let _ = s.pipeline.set_state(gst::State::Null);
        }
    }
}

pub struct GstAudioSink {
    device: u32,
    caps: gst::Caps,
    feed: Feed,
    unaligned_logged: bool,
    push_errors: u64,
}

impl GstAudioSink {
    pub fn new(device: u32) -> Result<Self> {
        gst::init().context("gstreamer::init")?;
        let caps = gst::Caps::from_str(roc_pipelines::ST2110_AUDIO_CAPS).map_err(|e| anyhow!("audio caps: {e}"))?;
        tracing::info!(device, "ST 2110: audio sink ready");
        Ok(GstAudioSink { device, caps, feed: Feed::new(), unaligned_logged: false, push_errors: 0 })
    }
}

impl AudioSink for GstAudioSink {
    fn chunk(&mut self, rtp_ts: u32, samples: Vec<u8>) {
        let latest = roc_pipelines::gst::st2110_audio_feed(self.device);
        let Some(feed) = self.feed.get(self.device, "audio", latest, &self.caps) else {
            return;
        };
        let age = media_age_ns(rtp_ts, 48_000);
        if age.is_none() && !self.unaligned_logged {
            self.unaligned_logged = true;
            tracing::warn!(
                device = self.device,
                "ST 2110 audio timestamps are not PTP-aligned; using arrival time (A/V sync not guaranteed)"
            );
        }
        if let Err(e) = push_timed(&feed, gst::Buffer::from_mut_slice(samples), age, CHUNK_NS) {
            self.push_errors += 1;
            if self.push_errors == 1 || self.push_errors % 1000 == 0 {
                tracing::debug!(device = self.device, error = ?e, count = self.push_errors, "ST 2110: audio push refused");
            }
        }
    }
}
