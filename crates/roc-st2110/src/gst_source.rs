//! GStreamer → transmit path: picture sources for ST 2110 senders.
//!
//! A source is a small live pipeline ending in an `appsink` whose frames
//! (already in the sender's wire format, UYVP / UYVY) go into a
//! [`FrameQueue`] the transmit thread takes one frame per period from.

use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSink;

use crate::format::VideoFormat;
use crate::tx::{FrameQueue, FrameRef};

/// A running picture source. Dropping it stops the pipeline (do that off
/// the transmit thread: it can block briefly).
pub struct PictureSource {
    pipeline: gst::Pipeline,
    pub queue: FrameQueue,
}

impl Drop for PictureSource {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

impl PictureSource {
    /// The test signal for sender `device`, into a frame queue.
    pub fn test_signal(device: u32, fmt: &VideoFormat, ident: &str) -> Result<Self> {
        let queue = FrameQueue::default();
        let q = queue.clone();
        let look = Look { ident: ident.to_string(), ..Look::default() };
        let pipeline = Self::launch(&format!("sender {device}"), &test_signal_desc(fmt, &look), fmt, move |f| q.push(f))?;
        Ok(PictureSource { pipeline, queue })
    }

    /// The test signal, each frame handed to `deliver` (e.g. onto the media bus).
    pub fn test_signal_to(what: &str, fmt: &VideoFormat, look: &Look, deliver: impl Fn(FrameRef) + Send + Sync + 'static) -> Result<Self> {
        let pipeline = Self::launch(what, &test_signal_desc(fmt, look), fmt, deliver)?;
        Ok(PictureSource { pipeline, queue: FrameQueue::default() })
    }

    fn launch(what: &str, desc: &str, fmt: &VideoFormat, deliver: impl Fn(FrameRef) + Send + Sync + 'static) -> Result<gst::Pipeline> {
        gst::init().context("gstreamer::init")?;
        let pipeline = gst::parse::launch(desc)
            .with_context(|| format!("{what}: {desc}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        let sink = pipeline
            .by_name("sink")
            .and_then(|e| e.downcast::<AppSink>().ok())
            .ok_or_else(|| anyhow!("no appsink"))?;
        let need = fmt.frame_bytes();
        let mut short_logged = false;
        let label = what.to_string();
        sink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let Some(buf) = sample.buffer() else { return Ok(gst::FlowSuccess::Ok) };
                    let Ok(map) = buf.map_readable() else { return Ok(gst::FlowSuccess::Ok) };
                    if map.len() < need {
                        if !short_logged {
                            short_logged = true;
                            tracing::warn!(source = %label, got = map.len(), need, "picture source: frame too small");
                        }
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    deliver(Arc::new(map[..need].to_vec()) as FrameRef);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let bus = pipeline.bus().ok_or_else(|| anyhow!("pipeline has no bus"))?;
        let label = what.to_string();
        bus.set_sync_handler(move |_, msg| {
            if let gst::MessageView::Error(e) = msg.view() {
                tracing::error!(source = %label, error = %e.error(), debug = ?e.debug(), "picture source error");
            }
            gst::BusSyncReply::Drop
        });
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| anyhow!("{what}: source won't start: {e}"))?;
        Ok(pipeline)
    }
}

/// `videotestsrc` patterns a test signal can show.
pub const PATTERNS: &[&str] = &[
    "smpte100", "smpte75", "smpte", "bar", "colors", "gradient", "zone-plate", "chroma-zone-plate", "checkers-1",
    "checkers-8", "circular", "pinwheel", "spokes", "ball", "snow", "black", "white", "red", "green", "blue", "solid-color",
];

/// What a test signal shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    /// One of [`PATTERNS`].
    pub pattern: String,
    /// `solid-color` only: 0xRRGGBB.
    pub color: u32,
    /// Top, centred.
    pub ident: String,
    /// Middle of the picture (empty: none).
    pub text: String,
    /// Date and time of day, bottom left.
    pub clock: bool,
    /// Running time, bottom right (a frozen picture is obvious).
    pub counter: bool,
}

impl Default for Look {
    fn default() -> Self {
        Look { pattern: "smpte100".into(), color: 0x808080, ident: String::new(), text: String::new(), clock: true, counter: true }
    }
}

/// The test signal's pipeline: pattern, then the text overlays asked for.
fn test_signal_desc(fmt: &VideoFormat, look: &Look) -> String {
    let pattern = if PATTERNS.contains(&look.pattern.as_str()) { look.pattern.as_str() } else { "smpte100" };
    let color = if pattern == "solid-color" { format!(" foreground-color=0x{:08x}", 0xff00_0000u32 | (look.color & 0xff_ffff)) } else { String::new() };
    let mut d = format!(
        "videotestsrc is-live=true pattern={pattern}{color} \
         ! video/x-raw,width={w},height={h},framerate={n}/{r},pixel-aspect-ratio=1/1 ",
        w = fmt.width,
        h = fmt.height,
        n = fmt.rate_num,
        r = fmt.rate_den,
    );
    // Sizes scale with the raster (tuned at 1080).
    let pt = |at1080: u32| at1080 * fmt.height / 1080;
    if !look.ident.trim().is_empty() {
        d += &format!(
            "! textoverlay text=\"{}\" valignment=top halignment=center font-desc=\"Sans Bold {}\" shaded-background=true ",
            escape(&look.ident),
            pt(44)
        );
    }
    if !look.text.trim().is_empty() {
        d += &format!(
            "! textoverlay text=\"{}\" valignment=center halignment=center font-desc=\"Sans Bold {}\" shaded-background=true ",
            escape(&look.text),
            pt(64)
        );
    }
    if look.clock {
        d += &format!(
            "! clockoverlay time-format=\"%Y-%m-%d  %H:%M:%S\" valignment=bottom halignment=left font-desc=\"Monospace Bold {}\" shaded-background=true ",
            pt(40)
        );
    }
    if look.counter {
        d += &format!(
            "! timeoverlay time-mode=running-time valignment=bottom halignment=right font-desc=\"Monospace Bold {}\" shaded-background=true ",
            pt(40)
        );
    }
    d += &format!("! videoconvert ! {} ! appsink name=sink sync=false max-buffers=2 drop=true", fmt.caps());
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt() -> VideoFormat {
        VideoFormat { width: 1920, height: 1080, rate_num: 25, rate_den: 1, interlaced: true, depth: 10, colorimetry: "BT709".into(), tcs: "SDR".into() }
    }

    #[test]
    fn overlays_follow_the_look() {
        let all = test_signal_desc(&fmt(), &Look { ident: "TX \"1\"".into(), text: "hello".into(), ..Look::default() });
        assert!(all.contains("pattern=smpte100 ") && all.contains("text=\"TX \\\"1\\\"\"") && all.contains("text=\"hello\""));
        assert!(all.contains("clockoverlay") && all.contains("timeoverlay"));
        let bare = test_signal_desc(&fmt(), &Look { pattern: "zone-plate".into(), clock: false, counter: false, ..Look::default() });
        assert!(bare.contains("pattern=zone-plate") && !bare.contains("overlay"));
        let solid = test_signal_desc(&fmt(), &Look { pattern: "solid-color".into(), color: 0x0000ff, ..Look::default() });
        assert!(solid.contains("foreground-color=0xff0000ff"));
        let bad = test_signal_desc(&fmt(), &Look { pattern: "no such".into(), ..Look::default() });
        assert!(bad.contains("pattern=smpte100 "));
    }
}
