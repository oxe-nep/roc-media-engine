//! Receive path → GStreamer. One small pipeline per receiver:
//!
//! video: `appsrc (UYVP/UYVY) → tee → intervideosink channel=st2110-rx{N}`
//!                                  `└→ 1 fps JPEG snapshot (optional)`
//! audio: `appsrc (S32LE 8 ch) → interaudiosink channel=st2110-rx{N}-audio`
//!
//! Channel pipelines (`device: ST 2110 (N)`) read them with `intervideosrc` /
//! `interaudiosrc`.

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSrc;

use crate::assembler::Frame;
use crate::format::VideoFormat;
use crate::stream::{AudioSink, FrameSink};

pub fn inter_channel(device: u32) -> String {
    roc_pipelines::st2110_inter_channel(device)
}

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
                "ST 2110 sink pipeline error"
            ),
            gst::MessageView::Warning(w) => tracing::warn!(device, what, error = %w.error(), "ST 2110 sink pipeline warning"),
            _ => {}
        }
        gst::BusSyncReply::Drop
    });
    Ok(())
}

pub struct GstSink {
    pipeline: gst::Pipeline,
    appsrc: AppSrc,
    device: u32,
    push_errors: u64,
}

fn caps_string(fmt: &VideoFormat) -> String {
    let interlace = if fmt.interlaced {
        "interlace-mode=interleaved,field-order=top-field-first"
    } else {
        "interlace-mode=progressive"
    };
    let colorimetry = match fmt.colorimetry.as_str() {
        "BT2020" => "bt2020",
        "BT601" => "bt601",
        _ => "bt709",
    };
    format!(
        "video/x-raw,format={},width={},height={},framerate={}/{},pixel-aspect-ratio=1/1,{interlace},colorimetry={colorimetry}",
        fmt.gst_format(),
        fmt.width,
        fmt.height,
        fmt.rate_num,
        fmt.rate_den,
    )
}

impl GstSink {
    pub fn new(device: u32, fmt: &VideoFormat, snapshot: Option<&Path>) -> Result<Self> {
        gst::init().context("gstreamer::init")?;
        let mut desc = format!(
            "appsrc name=src is-live=true format=time do-timestamp=true block=false \
               max-buffers=4 leaky-type=downstream caps=\"{caps}\" ! \
             tee name=t \
             t. ! queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream ! \
               intervideosink channel={chan} sync=false",
            caps = caps_string(fmt),
            chan = inter_channel(device),
        );
        if let Some(path) = snapshot {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
            }
            desc.push_str(&format!(
                " t. ! queue max-size-buffers=2 max-size-bytes=0 max-size-time=0 leaky=downstream ! \
                   videorate drop-only=true skip-to-first=true ! video/x-raw,framerate=1/1 ! \
                   videoconvert ! videoscale ! video/x-raw,width=640,height=360 ! \
                   jpegenc quality=85 ! \
                   multifilesink location=\"{}\" sync=false async=false post-messages=false",
                path.display()
            ));
        }
        let pipeline = gst::parse::launch(&desc)
            .with_context(|| format!("parse st2110 sink pipeline: {desc}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("st2110 sink is not a pipeline"))?;
        let appsrc = pipeline
            .by_name("src")
            .ok_or_else(|| anyhow!("appsrc missing"))?
            .downcast::<AppSrc>()
            .map_err(|_| anyhow!("src is not an appsrc"))?;

        watch_bus(&pipeline, device, "video")?;

        pipeline.set_state(gst::State::Playing).context("st2110 sink → PLAYING")?;
        tracing::info!(device, channel = %inter_channel(device), caps = %caps_string(fmt), "ST 2110: GStreamer sink running");
        Ok(GstSink { pipeline, appsrc, device, push_errors: 0 })
    }
}

impl FrameSink for GstSink {
    fn frame(&mut self, frame: Frame) {
        let buf = gst::Buffer::from_mut_slice(frame.buf);
        if let Err(e) = self.appsrc.push_buffer(buf) {
            self.push_errors += 1;
            if self.push_errors == 1 || self.push_errors % 1000 == 0 {
                tracing::warn!(device = self.device, error = ?e, count = self.push_errors, "ST 2110: appsrc push failed");
            }
        }
    }
}

impl Drop for GstSink {
    fn drop(&mut self) {
        let _ = self.appsrc.end_of_stream();
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

pub struct GstAudioSink {
    pipeline: gst::Pipeline,
    appsrc: AppSrc,
    device: u32,
    push_errors: u64,
}

impl GstAudioSink {
    pub fn new(device: u32) -> Result<Self> {
        gst::init().context("gstreamer::init")?;
        let desc = format!(
            "appsrc name=src is-live=true format=time do-timestamp=true block=false max-buffers=40 leaky-type=downstream caps=\"{caps}\" ! queue max-size-buffers=0 max-size-bytes=0 max-size-time=200000000 leaky=downstream ! interaudiosink channel={chan} sync=false",
            caps = roc_pipelines::ST2110_AUDIO_CAPS,
            chan = roc_pipelines::st2110_audio_channel(device),
        );
        let pipeline = gst::parse::launch(&desc)
            .with_context(|| format!("parse st2110 audio sink pipeline: {desc}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("st2110 audio sink is not a pipeline"))?;
        let appsrc = pipeline
            .by_name("src")
            .ok_or_else(|| anyhow!("appsrc missing"))?
            .downcast::<AppSrc>()
            .map_err(|_| anyhow!("src is not an appsrc"))?;
        watch_bus(&pipeline, device, "audio")?;
        pipeline.set_state(gst::State::Playing).context("st2110 audio sink → PLAYING")?;
        tracing::info!(device, channel = %roc_pipelines::st2110_audio_channel(device), "ST 2110: GStreamer audio sink running");
        Ok(GstAudioSink { pipeline, appsrc, device, push_errors: 0 })
    }
}

impl AudioSink for GstAudioSink {
    fn chunk(&mut self, samples: Vec<u8>) {
        if let Err(e) = self.appsrc.push_buffer(gst::Buffer::from_mut_slice(samples)) {
            self.push_errors += 1;
            if self.push_errors == 1 || self.push_errors % 1000 == 0 {
                tracing::warn!(device = self.device, error = ?e, count = self.push_errors, "ST 2110: audio appsrc push failed");
            }
        }
    }
}

impl Drop for GstAudioSink {
    fn drop(&mut self) {
        let _ = self.appsrc.end_of_stream();
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::parse_fmtp;

    #[test]
    fn caps_for_1080i_10bit() {
        let f = parse_fmtp("width=1920; height=1080; exactframerate=25; sampling=YCbCr-4:2:2; depth=10; interlace").unwrap();
        let c = caps_string(&f);
        assert!(c.contains("format=UYVP"));
        assert!(c.contains("framerate=25/1"));
        assert!(c.contains("interlace-mode=interleaved"));
    }
}
