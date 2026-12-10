//! Generator modules: sources that make media rather than receive it.
//!
//! `test-signal`: a test pattern (bars, ramps, zone plate, a solid colour, …)
//! with an ident, an optional text, the time of day and a running counter, in
//! a chosen format, and a tone (1 kHz at −18 dBFS unless set) on all eight
//! channels, on the media bus as `module:ID`. Senders that play it take its
//! format.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::format::VideoFormat;
use crate::gst_source::{Look, PictureSource, PATTERNS};
use crate::module::Module;
use crate::tap::StreamId;

/// Formats a generator can make, by name.
pub const FORMATS: &[&str] = &["1080i50", "1080p50", "1080p25", "720p50", "1080i5994", "1080p5994", "1080p2997", "720p5994"];

/// The `format` of a generator's config (`1080i50`, …; 10-bit unless
/// `depth` is 8).
pub fn format_arg(config: &Value) -> Result<VideoFormat, String> {
    let name = config["format"].as_str().ok_or("`format` is required, e.g. `1080i50`")?;
    let m = roc_nmos::senders::VideoMode::parse(name).ok_or_else(|| format!("unknown format `{name}` (try {})", FORMATS.join(", ")))?;
    let depth = match config["depth"].as_u64() {
        None | Some(10) => 10,
        Some(8) => 8,
        Some(d) => return Err(format!("`depth` must be 8 or 10, not {d}")),
    };
    Ok(VideoFormat {
        width: m.width,
        height: m.height,
        rate_num: m.rate_num,
        rate_den: m.rate_den,
        interlaced: m.interlaced,
        depth,
        colorimetry: "BT709".into(),
        tcs: "SDR".into(),
    })
}

/// A test signal's settings.
#[derive(Clone, Debug, PartialEq)]
struct Settings {
    fmt: VideoFormat,
    look: Look,
    /// Tone frequency (Hz) and level (dBFS); `None`: no audio.
    tone: Option<(u32, f64)>,
}

fn settings(stream: &StreamId, config: &Value) -> Result<Settings, String> {
    let fmt = format_arg(config)?;
    let text = |k: &str| -> Result<Option<String>, String> {
        match &config[k] {
            Value::Null => Ok(None),
            Value::String(s) if s.chars().count() <= 200 => Ok(Some(s.clone())),
            Value::String(_) => Err(format!("`{k}` is too long (200 characters at most)")),
            _ => Err(format!("`{k}` must be text")),
        }
    };
    let flag = |k: &str, default: bool| -> Result<bool, String> {
        match &config[k] {
            Value::Null => Ok(default),
            Value::Bool(b) => Ok(*b),
            _ => Err(format!("`{k}` must be true or false")),
        }
    };
    let pattern = text("pattern")?.unwrap_or_else(|| "smpte100".into());
    if !PATTERNS.contains(&pattern.as_str()) {
        return Err(format!("unknown pattern `{pattern}` (one of {})", PATTERNS.join(", ")));
    }
    let color = match text("color")? {
        None => 0x808080,
        Some(c) => {
            let h = c.trim().trim_start_matches('#');
            match u32::from_str_radix(h, 16) {
                Ok(v) if h.len() == 6 => v,
                _ => return Err(format!("`color` must be #RRGGBB, not `{c}`")),
            }
        }
    };
    let look = Look {
        pattern,
        color,
        ident: text("ident")?.unwrap_or_else(|| format!("TEST {stream}")),
        text: text("text")?.unwrap_or_default(),
        clock: flag("clock", true)?,
        counter: flag("counter", true)?,
    };
    let tone = if flag("tone", true)? {
        let hz = match &config["tone_hz"] {
            Value::Null => 1000,
            v => v.as_u64().filter(|f| (20..=20_000).contains(f)).ok_or("`tone_hz` must be 20–20000")? as u32,
        };
        let dbfs = match &config["tone_dbfs"] {
            Value::Null => -18.0,
            v => v.as_f64().filter(|d| (-60.0..=0.0).contains(d)).ok_or("`tone_dbfs` must be −60 to 0")?,
        };
        Some((hz, dbfs))
    } else {
        None
    };
    Ok(Settings { fmt, look, tone })
}

/// The `test-signal` module.
pub struct TestSignal {
    settings: Settings,
    frames: Arc<AtomicU64>,
    chunks: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    tone: Option<JoinHandle<()>>,
    picture: Option<PictureSource>,
}

impl TestSignal {
    /// Config: `{"format": "1080i50", "depth"?: 8|10, "pattern"?: name,
    /// "color"?: "#RRGGBB" (solid-color), "ident"?: text, "text"?: text,
    /// "clock"?: bool, "counter"?: bool, "tone"?: bool, "tone_hz"?: 20–20000,
    /// "tone_dbfs"?: −60–0}`.
    pub fn check(config: &Value) -> Result<(), String> {
        settings(&StreamId::Module("check".into()), config).map(|_| ())
    }

    pub fn start(stream: StreamId, config: &Value) -> Result<TestSignal, String> {
        let settings = settings(&stream, config)?;
        let fmt = settings.fmt.clone();
        let frames = Arc::new(AtomicU64::new(0));
        let chunks = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let picture = {
            let (stream, fmt2, frames) = (stream.clone(), fmt.clone(), frames.clone());
            PictureSource::test_signal_to(&stream.to_string(), &fmt, &settings.look, move |f| {
                crate::tap::publish_video(&stream, &fmt2, f);
                frames.fetch_add(1, Ordering::Relaxed);
            })
            .map_err(|e| format!("{e:#}"))?
        };
        let tone = if let Some((hz, dbfs)) = settings.tone {
            let (stream, chunks, stop) = (stream.clone(), chunks.clone(), stop.clone());
            Some(
                std::thread::Builder::new()
                    .name(format!("tone-{stream}"))
                    .spawn(move || tone(&stream, hz, dbfs, &chunks, &stop))
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        Ok(TestSignal { settings, frames, chunks, stop, tone, picture: Some(picture) })
    }
}

impl Drop for TestSignal {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.picture.take();
        if let Some(t) = self.tone.take() {
            let _ = t.join();
        }
    }
}

impl Module for TestSignal {
    fn status(&self) -> Value {
        let s = &self.settings;
        json!({
            "state": "running",
            "video_format": s.fmt.describe(),
            "pattern": s.look.pattern,
            "ident": s.look.ident,
            "frames": self.frames.load(Ordering::Relaxed),
            "audio_chunks": self.chunks.load(Ordering::Relaxed),
            "audio_channels": s.tone.map(|_| 8),
            "tone": s.tone.map(|(hz, dbfs)| format!("{hz} Hz at {dbfs} dBFS")),
        })
    }
}

/// Samples per published chunk (5 ms).
const CHUNK: usize = 240;

/// Sine samples (S32LE, the same on all eight channels) from sample `n` on.
struct Sine {
    step: f64,
    amp: f64,
    n: u64,
}

impl Sine {
    fn new(hz: u32, dbfs: f64) -> Sine {
        Sine { step: 2.0 * std::f64::consts::PI * hz as f64 / 48_000.0, amp: i32::MAX as f64 * 10f64.powf(dbfs / 20.0), n: 0 }
    }

    fn fill(&mut self, out: &mut [u8]) {
        for frame in out.chunks_exact_mut(8 * 4) {
            // Phase from the sample count, folded to keep it exact over days.
            let v = (self.amp * (self.step * (self.n % 48_000) as f64).sin()).round() as i32;
            self.n += 1;
            for ch in frame.chunks_exact_mut(4) {
                ch.copy_from_slice(&v.to_le_bytes());
            }
        }
    }
}

/// Publish the tone in real time: a chunk every 5 ms, as many as the clock
/// says are due (a stall of over 100 ms is skipped, not caught up).
fn tone(stream: &StreamId, hz: u32, dbfs: f64, chunks: &AtomicU64, stop: &AtomicBool) {
    let mut sine = Sine::new(hz, dbfs);
    let mut buf = vec![0u8; CHUNK * 8 * 4];
    let start = Instant::now();
    let mut sent: u64 = 0;
    while !stop.load(Ordering::Relaxed) {
        let due = start.elapsed().as_nanos() as u64 * 48 / 1_000_000;
        if due > sent + 48 * 100 {
            sent = due - due % CHUNK as u64;
        }
        while sent + CHUNK as u64 <= due {
            sine.fill(&mut buf);
            crate::tap::publish_audio(stream, &buf);
            chunks.fetch_add(1, Ordering::Relaxed);
            sent += CHUNK as u64;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_is_parsed() {
        let f = format_arg(&json!({ "format": "1080i50" })).unwrap();
        assert_eq!((f.width, f.height, f.rate_num, f.rate_den, f.interlaced, f.depth), (1920, 1080, 25, 1, true, 10));
        assert_eq!(format_arg(&json!({ "format": "720p50", "depth": 8 })).unwrap().depth, 8);
        assert!(format_arg(&json!({})).is_err());
        assert!(format_arg(&json!({ "format": "4k" })).is_err());
        assert!(format_arg(&json!({ "format": "1080p50", "depth": 12 })).is_err());
        for name in FORMATS {
            assert!(format_arg(&json!({ "format": name })).is_ok(), "{name}");
        }
    }

    #[test]
    fn tone_level_and_period() {
        let mut s = Sine::new(1000, -18.0);
        let mut buf = vec![0u8; 96 * 32];
        s.fill(&mut buf);
        let ch1: Vec<i32> = buf.chunks_exact(32).map(|f| i32::from_le_bytes(f[..4].try_into().unwrap())).collect();
        let peak = ch1.iter().map(|v| v.unsigned_abs()).max().unwrap() as f64;
        assert!((20.0 * (peak / i32::MAX as f64).log10() + 18.0).abs() < 0.01);
        assert_eq!(ch1[0], 0);
        assert_eq!(ch1[12], ch1[60]); // 48 samples a cycle
        assert!(buf.chunks_exact(32).all(|f| f[..4] == f[28..32])); // all channels alike
    }

    #[test]
    fn settings_are_checked() {
        let ok = json!({ "format": "1080i50", "pattern": "zone-plate", "text": "hi", "clock": false, "tone_hz": 440, "tone_dbfs": -20 });
        let s = settings(&StreamId::Module("t".into()), &ok).unwrap();
        assert_eq!((s.look.pattern.as_str(), s.look.text.as_str(), s.look.clock, s.tone), ("zone-plate", "hi", false, Some((440, -20.0))));
        assert_eq!(s.look.ident, "TEST module:t");
        let solid = settings(&StreamId::Module("t".into()), &json!({ "format": "720p50", "pattern": "solid-color", "color": "#00FF80" })).unwrap();
        assert_eq!(solid.look.color, 0x00ff80);
        assert!(settings(&StreamId::Module("t".into()), &json!({ "format": "1080i50", "tone": false })).unwrap().tone.is_none());
        for bad in [
            json!({ "format": "1080i50", "pattern": "plaid" }),
            json!({ "format": "1080i50", "color": "blue" }),
            json!({ "format": "1080i50", "tone_hz": 5 }),
            json!({ "format": "1080i50", "tone_dbfs": 3 }),
            json!({ "format": "1080i50", "clock": "yes" }),
            json!({ "format": "1080i50", "ident": 7 }),
        ] {
            assert!(settings(&StreamId::Module("t".into()), &bad).is_err(), "{bad}");
        }
    }
}
