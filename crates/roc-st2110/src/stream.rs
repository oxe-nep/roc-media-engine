//! What the receive thread runs: a stream (one NMOS receiver: video or audio)
//! and its depacketizer, which owns the essence-specific assembler and the
//! sink the output goes to.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;

use crate::assembler::{Assembler, Frame, LEGS};
use crate::audio::{AudioAssembler, AudioFormat};
use crate::clock::media_age_ns;
use crate::format::VideoFormat;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Video,
    Audio,
}

/// Device number + essence: one stream per NMOS receiver.
pub type StreamKey = (u32, Kind);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LegSpec {
    pub group: Ipv4Addr,
    pub source: Option<Ipv4Addr>,
    pub port: u16,
    pub interface_ip: Ipv4Addr,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Essence {
    Video(VideoFormat),
    Audio(AudioFormat),
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StreamSpec {
    /// Device number (receivers of `DeckLink IP 100G (N)`).
    pub device: u32,
    pub receiver_id: String,
    /// Index = leg (0 red, 1 blue); `None` = leg not routed.
    pub legs: [Option<LegSpec>; LEGS],
    pub essence: Essence,
}

impl StreamSpec {
    pub fn kind(&self) -> Kind {
        match self.essence {
            Essence::Video(_) => Kind::Video,
            Essence::Audio(_) => Kind::Audio,
        }
    }

    pub fn key(&self) -> StreamKey {
        (self.device, self.kind())
    }

    pub fn describe(&self) -> String {
        match &self.essence {
            Essence::Video(v) => v.describe(),
            Essence::Audio(a) => a.describe(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct StreamStatus {
    pub running: bool,
    pub error: Option<String>,
    /// Frames (video) or 5 ms chunks (audio) per second.
    pub units_per_sec: f64,
    pub stats: Value,
}

/// Where video frames go (GStreamer bridge, or nothing).
pub trait FrameSink: Send {
    fn frame(&mut self, frame: Frame);
}

/// Where audio chunks go: interleaved S32LE, 8 channels, 48 kHz, with the
/// RTP timestamp of the first sample.
pub trait AudioSink: Send {
    fn chunk(&mut self, rtp_ts: u32, samples: Vec<u8>);
}

pub struct NullSink;

impl FrameSink for NullSink {
    fn frame(&mut self, _frame: Frame) {}
}

impl AudioSink for NullSink {
    fn chunk(&mut self, _rtp_ts: u32, _samples: Vec<u8>) {}
}

/// Packet consumer for one stream; runs on the receive thread.
pub trait Depacketizer: Send {
    /// One RTP packet (UDP payload) from `leg`.
    fn push(&mut self, leg: usize, rtp: &[u8]);
    /// A frame the NIC delivered that is not IPv4/UDP or is multi-segment.
    fn bad_packet(&mut self);
    /// Periodic status publication (every ~500 ms).
    fn publish(&mut self);
    /// Stream is being removed.
    fn stopped(&mut self);
}

/// Rate bookkeeping shared by both depacketizers.
struct Rate {
    /// Start of the current measuring window.
    at: Instant,
    units: u64,
    /// Units at the previous call (for "any new units").
    last_units: u64,
    rate: f64,
}

/// Rates are measured over at least this long: over one 500 ms publish a
/// 25 fps stream counts 12 or 13 frames and reads 24 or 26 fps.
const RATE_WINDOW: f64 = 2.0;

impl Rate {
    fn new() -> Self {
        Rate { at: Instant::now(), units: 0, last_units: 0, rate: 0.0 }
    }

    /// (units/s over the last window, any new units since the previous call).
    fn tick(&mut self, units: u64) -> (f64, bool) {
        let fresh = units > self.last_units;
        self.last_units = units;
        let now = Instant::now();
        let dt = now.duration_since(self.at).as_secs_f64();
        if units < self.units {
            // Counter reset (stream restarted): start a new window.
            *self = Rate { at: now, units, last_units: units, rate: 0.0 };
        } else if dt >= RATE_WINDOW {
            self.rate = (units - self.units) as f64 / dt;
            self.at = now;
            self.units = units;
        }
        (self.rate, fresh)
    }
}

/// Media latency (capture → assembled, from the PTP-derived RTP timestamp)
/// over one publish interval.
#[derive(Default)]
struct Latency {
    n: u64,
    sum: i64,
    min: i64,
    max: i64,
}

impl Latency {
    fn add(&mut self, age_ns: i64) {
        if self.n == 0 {
            self.min = age_ns;
            self.max = age_ns;
        }
        self.n += 1;
        self.sum += age_ns;
        self.min = self.min.min(age_ns);
        self.max = self.max.max(age_ns);
    }

    /// `{min, avg, max}` in ms and reset; `null` if nothing was measured.
    fn take(&mut self) -> Value {
        let v = if self.n == 0 {
            Value::Null
        } else {
            let ms = |ns: i64| (ns as f64 / 1e5).round() / 10.0;
            serde_json::json!({"min": ms(self.min), "avg": ms(self.sum / self.n as i64), "max": ms(self.max)})
        };
        *self = Latency::default();
        v
    }
}

/// When the stream last had a problem a viewer could see (missing data after
/// the 2022-7 merge), from a counter of such events.
struct Problems {
    count: u64,
    last: Option<Instant>,
}

impl Problems {
    fn new() -> Self {
        Problems { count: 0, last: None }
    }

    fn update(&mut self, count: u64) {
        if count > self.count {
            self.last = Some(Instant::now());
        }
        self.count = count;
    }

    fn ago_s(&self) -> Option<f64> {
        self.last.map(|t| (t.elapsed().as_secs_f64() * 10.0).round() / 10.0)
    }

    /// No problem in the last `secs` seconds.
    fn clean_for(&self, secs: u64) -> bool {
        self.last.is_none_or(|t| t.elapsed().as_secs() >= secs)
    }
}

/// Seconds without problems before a stream counts as OK again.
const OK_AFTER_S: u64 = 10;

pub struct VideoDepay {
    device: u32,
    /// For pass-through taps (the assembler is mutably borrowed while emitting).
    fmt: VideoFormat,
    asm: Assembler,
    sink: Box<dyn FrameSink>,
    status: Arc<Mutex<StreamStatus>>,
    rate: Rate,
    latency: Latency,
    problems: Problems,
    started: Instant,
}

impl VideoDepay {
    pub fn new(device: u32, fmt: VideoFormat, sink: Box<dyn FrameSink>, status: Arc<Mutex<StreamStatus>>) -> Self {
        publish_video_input(device, &fmt, false);
        let asm = Assembler::new(fmt.clone());
        // In flight: 2 assembling + queued in GStreamer (appsrc 4, queues 3+2).
        asm.prefill(8);
        VideoDepay {
            device,
            fmt,
            asm,
            sink,
            status,
            rate: Rate::new(),
            latency: Latency::default(),
            problems: Problems::new(),
            started: Instant::now(),
        }
    }

    fn stats_json(&mut self, rate: f64) -> Value {
        let unrecovered = self.asm.packets_unrecovered();
        self.asm.stats.packets_expected = self.asm.packets_expected();
        let st = &self.asm.stats;
        self.problems.update(st.frames_incomplete + st.frames_missing + unrecovered + st.resets);
        let fmt = self.asm.format();
        let nominal = fmt.rate_num as f64 / fmt.rate_den as f64;
        let mut v = serde_json::to_value(st).unwrap_or(Value::Null);
        if let Some(o) = v.as_object_mut() {
            o.insert("packets_unrecovered".into(), unrecovered.into());
            o.insert("frame_rate_nominal".into(), ((nominal * 1000.0).round() / 1000.0).into());
            o.insert("latency_ms".into(), self.latency.take());
            o.insert("last_problem_s_ago".into(), self.problems.ago_s().into());
            o.insert("uptime_s".into(), self.started.elapsed().as_secs().into());
            let flowing = (rate - nominal).abs() < nominal * 0.05;
            o.insert("ok".into(), (flowing && self.problems.clean_for(OK_AFTER_S)).into());
            if let Some(Value::Array(legs)) = o.get_mut("legs") {
                for leg in legs.iter_mut().filter_map(|l| l.as_object_mut()) {
                    let lost = leg.get("lost").and_then(Value::as_u64).unwrap_or(0);
                    leg.insert("recovered".into(), lost.saturating_sub(unrecovered).into());
                }
            }
        }
        v
    }
}

/// Is `device` published as MXL flows? (Per frame, on the receive worker.)
#[cfg(feature = "mxl")]
use crate::mxl_out::wants as mxl_wants;
#[cfg(not(feature = "mxl"))]
#[inline]
fn mxl_wants(_device: u32) -> bool {
    false
}

impl Depacketizer for VideoDepay {
    fn push(&mut self, leg: usize, rtp: &[u8]) {
        let sink = &mut self.sink;
        let latency = &mut self.latency;
        let (device, fmt) = (self.device, &self.fmt);
        self.asm.push(leg, rtp, &mut |mut f| {
            if let Some(age) = media_age_ns(f.rtp_ts, 90_000) {
                latency.add(age);
            }
            // A sender or a recording uses this input: share the frame (no
            // copy, no work here).
            let rec = crate::recorder::wants(device);
            let mxl = mxl_wants(device);
            if rec || mxl || crate::tap::wants_video(device) {
                let shared = f.buf.share();
                if rec || mxl {
                    let r: crate::tx::FrameRef = shared.clone();
                    if rec {
                        crate::recorder::offer_video(device, fmt, f.rtp_ts, &r);
                    }
                    #[cfg(feature = "mxl")]
                    if mxl {
                        crate::mxl_out::offer_video(device, fmt, f.rtp_ts, &r);
                    }
                }
                crate::tap::offer_video(device, fmt, shared);
            }
            sink.frame(f)
        });
    }

    fn bad_packet(&mut self) {
        self.asm.stats.packets_bad += 1;
    }

    fn publish(&mut self) {
        let (rate, fresh) = self.rate.tick(self.asm.stats.frames);
        let stats = self.stats_json(rate);
        {
            let mut s = self.status.lock();
            s.units_per_sec = rate;
            s.stats = stats;
        }
        crate::recorder::note_format(self.device, self.asm.format());
        publish_video_input(self.device, self.asm.format(), fresh);
    }

    fn stopped(&mut self) {
        let stats = self.stats_json(0.0);
        let mut s = self.status.lock();
        s.running = false;
        s.units_per_sec = 0.0;
        s.stats = stats;
        drop(s);
        roc_pipelines::publish_st2110_input(self.device, None);
    }
}

/// Report video format + liveness to the capture side (channel `ST 2110 (N)`).
fn publish_video_input(device: u32, fmt: &VideoFormat, receiving: bool) {
    let mode = roc_pipelines::mode_from_geometry(
        fmt.width as i32,
        fmt.height as i32,
        fmt.rate_num as i32,
        fmt.rate_den as i32,
        fmt.interlaced,
    );
    roc_pipelines::publish_st2110_input(
        device,
        Some(roc_pipelines::St2110Input {
            mode,
            gst_format: fmt.gst_format(),
            caps: fmt.caps(),
            width: fmt.width,
            height: fmt.height,
            rate_num: fmt.rate_num,
            rate_den: fmt.rate_den,
            receiving,
            updated: Instant::now(),
        }),
    );
}

pub struct AudioDepay {
    device: u32,
    asm: AudioAssembler,
    sink: Box<dyn AudioSink>,
    status: Arc<Mutex<StreamStatus>>,
    rate: Rate,
    latency: Latency,
    problems: Problems,
    started: Instant,
    publishes: u64,
}

impl AudioDepay {
    pub fn new(device: u32, fmt: AudioFormat, sink: Box<dyn AudioSink>, status: Arc<Mutex<StreamStatus>>) -> Self {
        AudioDepay {
            device,
            asm: AudioAssembler::new(fmt),
            sink,
            status,
            rate: Rate::new(),
            latency: Latency::default(),
            problems: Problems::new(),
            started: Instant::now(),
            publishes: 0,
        }
    }

    fn stats_json(&mut self, rate: f64) -> Value {
        let st = &self.asm.stats;
        // Late packets alone are not a problem: the other leg had those
        // samples (if it had not, they count as frames_lost).
        self.problems.update(st.frames_lost + st.resets);
        let mut v = serde_json::to_value(st).unwrap_or(Value::Null);
        if let Some(o) = v.as_object_mut() {
            o.insert("latency_ms".into(), self.latency.take());
            o.insert("last_problem_s_ago".into(), self.problems.ago_s().into());
            o.insert("uptime_s".into(), self.started.elapsed().as_secs().into());
            // 200 chunks/s = 48 kHz in 5 ms chunks.
            let flowing = (rate - 200.0).abs() < 10.0;
            o.insert("ok".into(), (flowing && self.problems.clean_for(OK_AFTER_S)).into());
        }
        v
    }
}

impl Depacketizer for AudioDepay {
    fn push(&mut self, leg: usize, rtp: &[u8]) {
        let sink = &mut self.sink;
        let latency = &mut self.latency;
        let rate = self.asm.format().rate;
        let device = self.device;
        let kept = self.asm.kept_channels();
        self.asm.push_full(leg, rtp, &mut |ts, c, full| {
            if let Some(age) = media_age_ns(ts, rate) {
                latency.add(age);
            }
            crate::tap::offer_audio(device, &c);
            crate::monitor::offer(device, kept, full);
            crate::recorder::offer_audio(device, ts, full);
            #[cfg(feature = "mxl")]
            if mxl_wants(device) {
                crate::mxl_out::offer_audio(device, ts, rate, kept, full);
            }
            sink.chunk(ts, c)
        });
    }

    fn bad_packet(&mut self) {
        self.asm.stats.packets_bad += 1;
    }

    fn publish(&mut self) {
        let (rate, _) = self.rate.tick(self.asm.stats.chunks);
        let stats = self.stats_json(rate);
        // Worst lateness is a ~10 s window (publish runs every 500 ms).
        self.publishes += 1;
        if self.publishes % 20 == 0 {
            self.asm.stats.legs.iter_mut().for_each(|l| l.late_max_us = 0);
        }
        let mut s = self.status.lock();
        s.units_per_sec = rate;
        s.stats = stats;
    }

    fn stopped(&mut self) {
        let stats = self.stats_json(0.0);
        let mut s = self.status.lock();
        s.running = false;
        s.units_per_sec = 0.0;
        s.stats = stats;
    }
}
