//! Map DeckLink/GST caps ↔ mode enum names, and probe live input format.

use serde::{Deserialize, Serialize};

fn default_bit_depth() -> u8 {
    8
}

/// Snapshot of what we believe the input is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputFormat {
    pub mode: String,
    pub width: i32,
    pub height: i32,
    pub fps_num: i32,
    pub fps_den: i32,
    pub interlaced: bool,
    /// Luma bit depth from live caps (8 or 10). Defaults to 8 when unknown.
    #[serde(default = "default_bit_depth")]
    pub bit_depth: u8,
}

impl InputFormat {
    /// Short UI label, e.g. `1080p50`.
    pub fn summary(&self) -> String {
        if !self.mode.is_empty() {
            return self.mode.clone();
        }
        let scan = if self.interlaced { "i" } else { "p" };
        let fps = if self.fps_den == 1 {
            format!("{}", self.fps_num)
        } else {
            format!("{}/{}", self.fps_num, self.fps_den)
        };
        format!("{}x{}{}{}", self.width, self.height, scan, fps)
    }

    /// Verbose label for logs/tooltips.
    pub fn detail(&self) -> String {
        let scan = if self.interlaced { "i" } else { "p" };
        format!(
            "{}x{}{}{}/{} · {}-bit ({})",
            self.width,
            self.height,
            scan,
            self.fps_num,
            self.fps_den,
            self.bit_depth.max(8),
            self.mode
        )
    }
}

/// Map raw video geometry to a GStreamer `decklinkvideosrc` mode name.
pub fn mode_from_geometry(
    width: i32,
    height: i32,
    fps_num: i32,
    fps_den: i32,
    interlaced: bool,
) -> Option<&'static str> {
    if fps_den <= 0 || fps_num <= 0 {
        return None;
    }
    let fps = fps_num as f64 / fps_den as f64;

    match (width, height, interlaced) {
        (1920, 1080, false) => {
            if approx(fps, 50.0) {
                Some("1080p50")
            } else if approx(fps, 25.0) {
                Some("1080p25")
            } else if approx(fps, 30.0) {
                Some("1080p30")
            } else if approx(fps, 29.97) {
                Some("1080p2997")
            } else if approx(fps, 24.0) {
                Some("1080p24")
            } else if approx(fps, 23.976) {
                Some("1080p2398")
            } else if approx(fps, 60.0) {
                Some("1080p60")
            } else if approx(fps, 59.94) {
                Some("1080p5994")
            } else {
                None
            }
        }
        (1920, 1080, true) => {
            if approx(fps, 25.0) || approx(fps, 50.0) {
                Some("1080i50")
            } else if approx(fps, 29.97) || approx(fps, 59.94) {
                Some("1080i5994")
            } else if approx(fps, 30.0) || approx(fps, 60.0) {
                Some("1080i60")
            } else {
                None
            }
        }
        (1280, 720, false) => {
            if approx(fps, 50.0) {
                Some("720p50")
            } else if approx(fps, 60.0) {
                Some("720p60")
            } else if approx(fps, 59.94) {
                Some("720p5994")
            } else {
                None
            }
        }
        (3840, 2160, false) => {
            if approx(fps, 50.0) {
                Some("2160p50")
            } else if approx(fps, 25.0) {
                Some("2160p25")
            } else if approx(fps, 60.0) {
                Some("2160p60")
            } else {
                None
            }
        }
        _ => None,
    }
}

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.08
}

/// Map a DeckLink SDK `BMDDisplayMode` four-cc (e.g. `'Hi50'`) to the
/// GStreamer `decklinkvideosrc` mode name. `None` for unknown / unsupported.
pub fn gst_mode_from_bmd_code(code: u32) -> Option<&'static str> {
    Some(match &code.to_be_bytes() {
        b"23ps" => "1080p2398",
        b"24ps" => "1080p24",
        b"Hp25" => "1080p25",
        b"Hp29" => "1080p2997",
        b"Hp30" => "1080p30",
        b"Hp50" => "1080p50",
        b"Hp59" => "1080p5994",
        b"Hp60" => "1080p60",
        b"Hi50" => "1080i50",
        b"Hi59" => "1080i5994",
        b"Hi60" => "1080i60",
        b"hp50" => "720p50",
        b"hp59" => "720p5994",
        b"hp60" => "720p60",
        b"4k25" => "2160p25",
        b"4k50" => "2160p50",
        b"4k59" => "2160p5994",
        b"4k60" => "2160p60",
        _ => return None,
    })
}

pub fn is_auto_mode(mode: &str) -> bool {
    let m = mode.trim().to_ascii_lowercase();
    m.is_empty() || m == "auto"
}

/// Map GST DeckLink mode name → BMD playout code used by the UI / `format_code`.
pub fn bmd_code_from_gst_mode(mode: &str) -> &'static str {
    match mode.trim() {
        "1080p50" | "1080i50" => "Hp50",
        "1080p25" => "Hp25",
        "1080p5994" | "1080i5994" => "Hp59.94",
        "1080p60" | "1080i60" => "Hp59.94",
        "720p50" => "Hp50",
        other if other.eq_ignore_ascii_case("Hp50") => "Hp50",
        other if other.eq_ignore_ascii_case("Hi50") => "Hp50",
        other if other.eq_ignore_ascii_case("Hp25") => "Hp25",
        other if other.eq_ignore_ascii_case("Hp59.94") || other.eq_ignore_ascii_case("Hp5994") => {
            "Hp59.94"
        }
        _ => "Hp50",
    }
}

/// Progressive sink mode for playout (interlaced sources → progressive OUT).
pub fn playout_sink_mode_from_input(fmt: &InputFormat) -> String {
    let mode = if fmt.mode.is_empty() {
        mode_from_geometry(fmt.width, fmt.height, fmt.fps_num, fmt.fps_den, fmt.interlaced)
            .unwrap_or("1080p50")
            .to_string()
    } else {
        fmt.mode.clone()
    };
    match mode.as_str() {
        "1080i50" => "1080p50".into(),
        "1080i5994" => "1080p5994".into(),
        "1080i60" => "1080p60".into(),
        other => other.to_string(),
    }
}

/// Resolve format_code for playout: explicit override, else probe, else Hp50.
pub fn resolve_playout_format_code(configured: Option<&str>, source: &str) -> String {
    let cfg = configured.unwrap_or("auto").trim();
    if !is_auto_mode(cfg) {
        return if let Some(fc) = roc_devices::FormatCode::parse(cfg) {
            fc.as_bmd_str().to_string()
        } else {
            cfg.to_string()
        };
    }
    // SRT listeners have no media until a caller connects — probing just burns
    // 4s and always falls back. Skip probe; lock Hp50 until mid-stream adapt exists.
    if source.contains("mode=listener") || source.contains("0.0.0.0") {
        return "Hp50".into();
    }
    #[cfg(feature = "gst")]
    {
        match probe_playout_source(source, 4000) {
            Ok(fmt) => {
                let sink = playout_sink_mode_from_input(&fmt);
                bmd_code_from_gst_mode(&sink).to_string()
            }
            Err(err) => {
                tracing::warn!(error = %err, %source, "playout format probe failed — falling back to Hp50");
                "Hp50".into()
            }
        }
    }
    #[cfg(not(feature = "gst"))]
    {
        let _ = source;
        "Hp50".into()
    }
}

#[cfg(feature = "gst")]
mod gst_probe {
    use super::*;
    use anyhow::{anyhow, Context, Result};
    use gstreamer::prelude::*;

    use crate::describe::decklink_device_number;

    pub fn format_from_caps(caps: &gstreamer::Caps) -> Option<InputFormat> {
        let s = caps.structure(0)?;
        let width = s.get::<i32>("width").ok()?;
        let height = s.get::<i32>("height").ok()?;
        let fr = s.get::<gstreamer::Fraction>("framerate").ok()?;
        let fps_num = fr.numer();
        let fps_den = fr.denom();
        let fps = fps_num as f64 / fps_den as f64;
        let interlaced = match s.get::<&str>("interlace-mode") {
            Ok("progressive") | Ok("progressive-frame") => false,
            Ok(_) => true,
            Err(_) => {
                // DeckLink sometimes omits interlace-mode. Broadcast 1080@25 is almost always i50.
                width == 1920 && height == 1080 && (fps - 25.0).abs() < 0.5
            }
        };
        let bit_depth = {
            if let Ok(depth) = s.get::<i32>("bit-depth-luma") {
                if depth >= 10 {
                    10
                } else if depth > 0 {
                    depth as u8
                } else {
                    8
                }
            } else if let Ok(fmt) = s.get::<&str>("format") {
                let f = fmt.to_ascii_uppercase();
                if f.contains("V210")
                    || f.contains("UYVP")
                    || f.contains("R210")
                    || f.contains("P010")
                    || f.contains("Y210")
                {
                    10
                } else {
                    8
                }
            } else {
                8
            }
        };
        let mode = mode_from_geometry(width, height, fps_num, fps_den, interlaced)?.to_string();
        Some(InputFormat {
            mode,
            width,
            height,
            fps_num,
            fps_den,
            interlaced,
            bit_depth,
        })
    }

    /// Brief probe: open DeckLink in `mode=auto`, wait for stable caps, map to mode.
    pub fn probe_input_format(device: &str, timeout_ms: u64) -> Result<InputFormat> {
        let dev = decklink_device_number(device);
        let launch = format!(
            "decklinkvideosrc name=dlsrc device-number={dev} mode=auto drop-no-signal-frames=false ! fakesink sync=false"
        );
        let pipeline = gstreamer::parse::launch(&launch)
            .context("parse probe pipeline")?
            .downcast::<gstreamer::Pipeline>()
            .map_err(|_| anyhow!("probe launch not a Pipeline"))?;

        let dl = pipeline
            .by_name("dlsrc")
            .ok_or_else(|| anyhow!("dlsrc missing in probe"))?;
        let pad = dl.static_pad("src").ok_or_else(|| anyhow!("no src pad"))?;

        pipeline
            .set_state(gstreamer::State::Playing)
            .context("probe PLAYING")?;

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let mut best: Option<InputFormat> = None;
        while std::time::Instant::now() < deadline {
            if let Some(caps) = pad.current_caps() {
                if let Some(fmt) = format_from_caps(&caps) {
                    // Prefer HD; if we ever see interlaced for the same geometry, keep that
                    // (DeckLink often flickers progressive first on i50).
                    let take = match &best {
                        None => true,
                        Some(prev) if fmt.width >= 1280 && prev.width < 1280 => true,
                        Some(prev)
                            if fmt.width == prev.width
                                && fmt.height == prev.height
                                && fmt.interlaced
                                && !prev.interlaced =>
                        {
                            true
                        }
                        Some(prev) if fmt.width >= 1280 && prev.width >= 1280 => false,
                        Some(_) => fmt.width >= 1280,
                    };
                    if take {
                        best = Some(fmt.clone());
                    }
                    // Only stop early once we have a confident interlaced HD lock.
                    if fmt.width >= 1280 && fmt.interlaced {
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let _ = pipeline.set_state(gstreamer::State::Null);
        best.ok_or_else(|| anyhow!("no input caps on {device} within {timeout_ms}ms"))
    }

    /// Probe file or SRT source video geometry (decode to raw caps, no DeckLink).
    pub fn probe_playout_source(source: &str, timeout_ms: u64) -> Result<InputFormat> {
        crate::validate_playout_source(source)?;
        let src = if source.starts_with("srt://") {
            format!("srtsrc uri=\"{source}\" ! tsdemux name=d")
        } else if source.ends_with(".ts") {
            format!("filesrc location=\"{source}\" ! tsdemux name=d")
        } else {
            format!("filesrc location=\"{source}\" ! qtdemux name=d")
        };
        let launch = format!(
            "{src} \
             d. ! queue ! video/x-h264 ! h264parse ! avdec_h264 ! videoconvert ! \
             video/x-raw ! fakesink name=vsink sync=false"
        );
        let pipeline = gstreamer::parse::launch(&launch)
            .context("parse playout probe pipeline")?
            .downcast::<gstreamer::Pipeline>()
            .map_err(|_| anyhow!("playout probe launch not a Pipeline"))?;

        let sink = pipeline
            .by_name("vsink")
            .ok_or_else(|| anyhow!("vsink missing in playout probe"))?;
        let pad = sink
            .static_pad("sink")
            .ok_or_else(|| anyhow!("no sink pad on vsink"))?;

        pipeline
            .set_state(gstreamer::State::Playing)
            .context("playout probe PLAYING")?;

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let mut best: Option<InputFormat> = None;
        while std::time::Instant::now() < deadline {
            if let Some(caps) = pad.current_caps() {
                if let Some(fmt) = format_from_caps(&caps) {
                    best = Some(fmt);
                    break;
                }
            }
            // Also try peer caps if sink has not negotiated yet.
            if let Some(peer) = pad.peer() {
                if let Some(caps) = peer.current_caps() {
                    if let Some(fmt) = format_from_caps(&caps) {
                        best = Some(fmt);
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let _ = pipeline.set_state(gstreamer::State::Null);
        best.ok_or_else(|| anyhow!("no video caps from playout source within {timeout_ms}ms"))
    }

    /// Best-effort media duration for a local file (seconds).
    pub fn probe_file_duration(path: &str, timeout_ms: u64) -> Option<f64> {
        crate::validate_launch_value(path).ok()?;
        let src = if path.ends_with(".ts") {
            format!("filesrc location=\"{path}\" ! tsdemux name=d")
        } else {
            format!("filesrc location=\"{path}\" ! qtdemux name=d")
        };
        let launch = format!(
            "{src} \
             d. ! queue ! video/x-h264 ! h264parse ! fakesink name=vsink sync=false"
        );
        let pipeline = gstreamer::parse::launch(&launch).ok()?
            .downcast::<gstreamer::Pipeline>()
            .ok()?;
        pipeline.set_state(gstreamer::State::Paused).ok()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let mut duration = None;
        while std::time::Instant::now() < deadline {
            if let Some(t) = pipeline.query_duration::<gstreamer::ClockTime>() {
                let sec = t.nseconds() as f64 / 1_000_000_000.0;
                if sec.is_finite() && sec > 0.0 {
                    duration = Some(sec);
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        let _ = pipeline.set_state(gstreamer::State::Null);
        duration
    }

    /// How many stereo pairs / codec kind to feed DeckLink (encode uses 1 or 4 AAC).
    #[derive(Debug, Clone)]
    pub struct PlayoutAudioProbe {
        pub pairs: usize,
        pub compressed: bool,
        pub video_codec: String,
        pub audio_codec: String,
        pub audio_tracks: usize,
        /// Total PCM channels after layout (e.g. 8 for 4×stereo).
        pub audio_channels: u32,
    }

    /// Probe media codecs + audio layout via ffprobe (with safe defaults).
    pub fn probe_playout_audio(source: &str) -> PlayoutAudioProbe {
        let default = PlayoutAudioProbe {
            pairs: 1,
            compressed: true,
            video_codec: String::new(),
            audio_codec: "aac".into(),
            audio_tracks: 1,
            audio_channels: 2,
        };
        if crate::validate_playout_source(source).is_err() {
            return default;
        }
        if source.starts_with("srt://") {
            // Our encode egress is 4×AAC stereo pairs → 8ch DeckLink (same as file REC).
            return PlayoutAudioProbe {
                pairs: 4,
                compressed: true,
                video_codec: "h264".into(),
                audio_codec: "aac".into(),
                audio_tracks: 4,
                audio_channels: 8,
            };
        }

        let video_codec = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name",
                "-of",
                "csv=p=0",
                source,
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_default();

        let Ok(audio_out) = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=codec_name,channels",
                "-of",
                "csv=p=0",
                source,
            ])
            .output()
        else {
            let mut d = default;
            d.video_codec = video_codec;
            return d;
        };
        if !audio_out.status.success() {
            let mut d = default;
            d.video_codec = video_codec;
            return d;
        }

        let text = String::from_utf8_lossy(&audio_out.stdout);
        let mut tracks: Vec<(String, u32)> = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split(',');
            let codec = parts.next().unwrap_or("").trim();
            let ch = parts
                .next()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(2)
                .max(1);
            if codec.is_empty() {
                continue;
            }
            tracks.push((codec.to_string(), ch));
        }
        if tracks.is_empty() {
            let mut d = default;
            d.video_codec = video_codec;
            return d;
        }
        let audio_codec = tracks[0].0.clone();
        let compressed = tracks.iter().any(|(codec, _)| {
            !matches!(
                codec.as_str(),
                "pcm_s16le" | "pcm_s24le" | "pcm_s32le" | "pcm_f32le"
            )
        });
        let audio_tracks = tracks.len();
        let audio_channels: u32 = tracks.iter().map(|(_, ch)| *ch).sum();
        let pairs = if audio_tracks == 1 {
            1
        } else {
            audio_tracks.clamp(1, 4)
        };
        PlayoutAudioProbe {
            pairs,
            compressed,
            video_codec,
            audio_codec,
            audio_tracks,
            audio_channels: audio_channels.max(2),
        }
    }
}

#[cfg(feature = "gst")]
pub use gst_probe::{
    format_from_caps, probe_file_duration, probe_input_format, probe_playout_audio,
    probe_playout_source, PlayoutAudioProbe,
};

#[cfg(not(feature = "gst"))]
pub fn probe_file_duration(_path: &str, _timeout_ms: u64) -> Option<f64> {
    None
}

/// Mock build: no DeckLink to probe (callers fall back to the configured mode).
#[cfg(not(feature = "gst"))]
pub fn probe_input_format(device: &str, _timeout_ms: u64) -> anyhow::Result<InputFormat> {
    anyhow::bail!("input probe unavailable without the gst feature ({device})")
}

#[cfg(not(feature = "gst"))]
#[derive(Debug, Clone)]
pub struct PlayoutAudioProbe {
    pub pairs: usize,
    pub compressed: bool,
    pub video_codec: String,
    pub audio_codec: String,
    pub audio_tracks: usize,
    pub audio_channels: u32,
}

#[cfg(not(feature = "gst"))]
pub fn probe_playout_audio(_source: &str) -> PlayoutAudioProbe {
    PlayoutAudioProbe {
        pairs: 1,
        compressed: true,
        video_codec: String::new(),
        audio_codec: "aac".into(),
        audio_tracks: 1,
        audio_channels: 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_1080p50() {
        assert_eq!(
            mode_from_geometry(1920, 1080, 50, 1, false),
            Some("1080p50")
        );
    }

    #[test]
    fn maps_1080i50() {
        assert_eq!(
            mode_from_geometry(1920, 1080, 25, 1, true),
            Some("1080i50")
        );
    }

    #[test]
    fn auto_mode() {
        assert!(is_auto_mode("auto"));
        assert!(is_auto_mode(""));
        assert!(!is_auto_mode("1080p50"));
    }

    #[test]
    fn bmd_from_gst_maps_interlace_to_hp50() {
        assert_eq!(bmd_code_from_gst_mode("1080i50"), "Hp50");
        assert_eq!(bmd_code_from_gst_mode("1080p50"), "Hp50");
    }

    #[test]
    fn playout_sink_forces_progressive() {
        let fmt = InputFormat {
            mode: "1080i50".into(),
            width: 1920,
            height: 1080,
            fps_num: 25,
            fps_den: 1,
            interlaced: true,
            bit_depth: 8,
        };
        assert_eq!(playout_sink_mode_from_input(&fmt), "1080p50");
    }

    #[test]
    fn bmd_fourcc_maps_to_gst_mode() {
        // Values straight from DeckLinkAPIModes.h (SDK 16.0).
        assert_eq!(gst_mode_from_bmd_code(0x48693530), Some("1080i50")); // 'Hi50'
        assert_eq!(gst_mode_from_bmd_code(0x48703530), Some("1080p50")); // 'Hp50'
        assert_eq!(gst_mode_from_bmd_code(0x48703235), Some("1080p25")); // 'Hp25'
        assert_eq!(gst_mode_from_bmd_code(0x68703530), Some("720p50")); // 'hp50'
        assert_eq!(gst_mode_from_bmd_code(0x346B3530), Some("2160p50")); // '4k50'
        assert_eq!(gst_mode_from_bmd_code(0x69756E6B), None); // 'iunk' bmdModeUnknown
        assert_eq!(gst_mode_from_bmd_code(0), None);
    }
}
