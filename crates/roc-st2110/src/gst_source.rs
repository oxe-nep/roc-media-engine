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
use crate::tx::FrameQueue;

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
    /// Test signal: 100% bars, the ident, time of day and a running frame
    /// counter (so a frozen picture is obvious).
    pub fn test_signal(device: u32, fmt: &VideoFormat, ident: &str) -> Result<Self> {
        gst::init().context("gstreamer::init")?;
        let desc = format!(
            "videotestsrc is-live=true pattern=smpte100 \
             ! video/x-raw,width={w},height={h},framerate={n}/{d},pixel-aspect-ratio=1/1 \
             ! textoverlay text=\"{ident}\" valignment=top halignment=center font-desc=\"Sans Bold 44\" shaded-background=true \
             ! clockoverlay time-format=\"%Y-%m-%d  %H:%M:%S\" valignment=bottom halignment=left font-desc=\"Monospace Bold 40\" shaded-background=true \
             ! timeoverlay time-mode=running-time valignment=bottom halignment=right font-desc=\"Monospace Bold 40\" shaded-background=true \
             ! videoconvert \
             ! {caps} \
             ! appsink name=sink sync=false max-buffers=2 drop=true",
            w = fmt.width,
            h = fmt.height,
            n = fmt.rate_num,
            d = fmt.rate_den,
            ident = escape(ident),
            caps = fmt.caps(),
        );
        Self::launch(device, &desc, fmt)
    }

    fn launch(device: u32, desc: &str, fmt: &VideoFormat) -> Result<Self> {
        let pipeline = gst::parse::launch(desc)
            .with_context(|| format!("sender {device}: {desc}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        let sink = pipeline
            .by_name("sink")
            .and_then(|e| e.downcast::<AppSink>().ok())
            .ok_or_else(|| anyhow!("no appsink"))?;
        let queue = FrameQueue::default();
        let q = queue.clone();
        let need = fmt.frame_bytes();
        let mut short_logged = false;
        sink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let Some(buf) = sample.buffer() else { return Ok(gst::FlowSuccess::Ok) };
                    let Ok(map) = buf.map_readable() else { return Ok(gst::FlowSuccess::Ok) };
                    if map.len() < need {
                        if !short_logged {
                            short_logged = true;
                            tracing::warn!(device, got = map.len(), need, "ST 2110 sender: source frame too small");
                        }
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    q.push(Arc::new(map[..need].to_vec()));
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let bus = pipeline.bus().ok_or_else(|| anyhow!("pipeline has no bus"))?;
        bus.set_sync_handler(move |_, msg| {
            if let gst::MessageView::Error(e) = msg.view() {
                tracing::error!(device, error = %e.error(), debug = ?e.debug(), "ST 2110 sender source error");
            }
            gst::BusSyncReply::Drop
        });
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| anyhow!("sender {device}: source won't start: {e}"))?;
        Ok(PictureSource { pipeline, queue })
    }
}
