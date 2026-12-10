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
        let look = Look::standard(ident);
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
    /// Drawn in order (later ones on top).
    pub overlays: Vec<Overlay>,
}

/// What an overlay shows.
#[derive(Clone, Debug, PartialEq)]
pub enum OverlayKind {
    Text(String),
    /// Time of day, `strftime` format.
    Clock(String),
    /// Running time (`false`) or frame count (`true`): a frozen picture is obvious.
    Counter(bool),
}

/// A text on the picture.
#[derive(Clone, Debug, PartialEq)]
pub struct Overlay {
    pub kind: OverlayKind,
    /// Text height, % of the picture height.
    pub size: f64,
    /// Position, % (0 = left/top edge, 50 = centred, 100 = right/bottom edge;
    /// the text stays inside the picture).
    pub x: f64,
    pub y: f64,
    /// 0xRRGGBB.
    pub color: u32,
    /// `Sans`, `Serif` or `Monospace`.
    pub font: String,
    pub bold: bool,
    /// Darkened box behind the text, 0 (none) – 100 %.
    pub box_shade: u8,
    /// Outline and drop shadow.
    pub outline: bool,
}

/// Fonts an overlay can use.
pub const FONTS: &[&str] = &["Sans", "Serif", "Monospace"];

impl Overlay {
    /// Defaults for `kind`: white bold, a light box, centred.
    pub fn new(kind: OverlayKind) -> Overlay {
        let text = matches!(kind, OverlayKind::Text(_));
        Overlay {
            kind,
            size: if text { 4.5 } else { 3.5 },
            x: 50.0,
            y: 50.0,
            color: 0xffffff,
            font: if text { "Sans" } else { "Monospace" }.into(),
            bold: true,
            box_shade: 30,
            outline: true,
        }
    }

    pub fn at(mut self, x: f64, y: f64) -> Overlay {
        self.x = x;
        self.y = y;
        self
    }
}

impl Look {
    /// Bars with `ident` at the top, time of day bottom left and running
    /// time bottom right (the senders' own test signal).
    pub fn standard(ident: &str) -> Look {
        let mut overlays = Vec::new();
        if !ident.trim().is_empty() {
            overlays.push(Overlay::new(OverlayKind::Text(ident.to_string())).at(50.0, 6.0));
        }
        overlays.push(Overlay::new(OverlayKind::Clock(DEFAULT_CLOCK.into())).at(5.0, 94.0));
        overlays.push(Overlay::new(OverlayKind::Counter(false)).at(95.0, 94.0));
        Look { pattern: "smpte100".into(), color: 0x808080, overlays }
    }
}

pub const DEFAULT_CLOCK: &str = "%Y-%m-%d %H:%M:%S";

/// Pango markup escaping (the overlays render their text as markup).
fn markup(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// One overlay element for a picture `height` lines high.
fn overlay_desc(o: &Overlay, height: u32) -> Option<String> {
    let px = ((o.size * height as f64 / 100.0).round() as u32).max(6);
    let font = format!("{}{} {px}px", o.font, if o.bold { " Bold" } else { "" });
    let shade = (o.box_shade.min(100) as u32 * 255 / 100).max(1);
    let common = format!(
        "auto-resize=false halignment=position valignment=position xpos={:.4} ypos={:.4} font-desc=\"{}\" color=0x{:08x} \
         draw-outline={} draw-shadow={} shaded-background={} shading-value={shade} ",
        o.x.clamp(0.0, 100.0) / 100.0,
        o.y.clamp(0.0, 100.0) / 100.0,
        escape(&font),
        0xff00_0000u32 | (o.color & 0xff_ffff),
        o.outline,
        o.outline,
        o.box_shade > 0,
    );
    Some(match &o.kind {
        OverlayKind::Text(t) if t.trim().is_empty() => return None,
        OverlayKind::Text(t) => format!("! textoverlay text=\"{}\" {common}", escape(&markup(t))),
        OverlayKind::Clock(f) => format!("! clockoverlay time-format=\"{}\" {common}", escape(&markup(f))),
        OverlayKind::Counter(frames) => {
            format!("! timeoverlay time-mode={} {common}", if *frames { "buffer-count" } else { "running-time" })
        }
    })
}

/// The test signal's pipeline: pattern, then the overlays.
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
    for o in &look.overlays {
        if let Some(e) = overlay_desc(o, fmt.height) {
            d += &e;
        }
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
        let std = test_signal_desc(&fmt(), &Look::standard("TX \"1\" <a&b>"));
        assert!(std.contains("pattern=smpte100 "), "{std}");
        assert!(std.contains("text=\"TX \\\"1\\\" &lt;a&amp;b&gt;\""), "{std}");
        assert!(std.contains("clockoverlay") && std.contains("timeoverlay time-mode=running-time"));
        // Sizes in pixels of the raster, never scaled by the element.
        assert!(std.contains("font-desc=\"Sans Bold 49px\"") && std.contains("auto-resize=false"), "{std}");
        assert!(std.contains("xpos=0.5000 ypos=0.0600"));
        let mut o = Overlay::new(OverlayKind::Counter(true)).at(100.0, 0.0);
        o.box_shade = 0;
        o.outline = false;
        o.color = 0xff0000;
        o.bold = false;
        let bare = test_signal_desc(&fmt(), &Look { pattern: "zone-plate".into(), color: 0, overlays: vec![o] });
        assert!(bare.contains("pattern=zone-plate") && bare.contains("time-mode=buffer-count"));
        assert!(bare.contains("shaded-background=false") && bare.contains("draw-outline=false") && bare.contains("color=0xffff0000"));
        assert!(bare.contains("font-desc=\"Monospace 38px\""), "{bare}");
        let empty = Look { pattern: "black".into(), color: 0, overlays: vec![Overlay::new(OverlayKind::Text("  ".into()))] };
        assert!(!test_signal_desc(&fmt(), &empty).contains("overlay"));
        let solid = test_signal_desc(&fmt(), &Look { pattern: "solid-color".into(), color: 0x0000ff, overlays: vec![] });
        assert!(solid.contains("foreground-color=0xff0000ff"));
        let bad = test_signal_desc(&fmt(), &Look { pattern: "no such".into(), color: 0, overlays: vec![] });
        assert!(bad.contains("pattern=smpte100 "));
    }
}
