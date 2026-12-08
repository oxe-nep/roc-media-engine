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
    at: Instant,
    units: u64,
}

impl Rate {
    fn new() -> Self {
        Rate { at: Instant::now(), units: 0 }
    }

    /// (units/s since last call, any new units).
    fn tick(&mut self, units: u64) -> (f64, bool) {
        let now = Instant::now();
        let dt = now.duration_since(self.at).as_secs_f64();
        let fresh = units > self.units;
        let rate = if dt > 0.0 { (units - self.units) as f64 / dt } else { 0.0 };
        *self = Rate { at: now, units };
        (rate, fresh)
    }
}

pub struct VideoDepay {
    device: u32,
    asm: Assembler,
    sink: Box<dyn FrameSink>,
    status: Arc<Mutex<StreamStatus>>,
    rate: Rate,
}

impl VideoDepay {
    pub fn new(device: u32, fmt: VideoFormat, sink: Box<dyn FrameSink>, status: Arc<Mutex<StreamStatus>>) -> Self {
        publish_video_input(device, &fmt, false);
        let asm = Assembler::new(fmt);
        // In flight: 2 assembling + queued in GStreamer (appsrc 4, queues 3+2).
        asm.prefill(8);
        VideoDepay { device, asm, sink, status, rate: Rate::new() }
    }
}

impl Depacketizer for VideoDepay {
    fn push(&mut self, leg: usize, rtp: &[u8]) {
        let sink = &mut self.sink;
        self.asm.push(leg, rtp, &mut |f| sink.frame(f));
    }

    fn bad_packet(&mut self) {
        self.asm.stats.packets_bad += 1;
    }

    fn publish(&mut self) {
        let (rate, fresh) = self.rate.tick(self.asm.stats.frames);
        {
            let mut s = self.status.lock();
            s.units_per_sec = rate;
            s.stats = serde_json::to_value(&self.asm.stats).unwrap_or(Value::Null);
        }
        publish_video_input(self.device, self.asm.format(), fresh);
    }

    fn stopped(&mut self) {
        let mut s = self.status.lock();
        s.running = false;
        s.units_per_sec = 0.0;
        s.stats = serde_json::to_value(&self.asm.stats).unwrap_or(Value::Null);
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
    asm: AudioAssembler,
    sink: Box<dyn AudioSink>,
    status: Arc<Mutex<StreamStatus>>,
    rate: Rate,
}

impl AudioDepay {
    pub fn new(fmt: AudioFormat, sink: Box<dyn AudioSink>, status: Arc<Mutex<StreamStatus>>) -> Self {
        AudioDepay { asm: AudioAssembler::new(fmt), sink, status, rate: Rate::new() }
    }
}

impl Depacketizer for AudioDepay {
    fn push(&mut self, leg: usize, rtp: &[u8]) {
        let sink = &mut self.sink;
        self.asm.push(leg, rtp, &mut |ts, c| sink.chunk(ts, c));
    }

    fn bad_packet(&mut self) {
        self.asm.stats.packets_bad += 1;
    }

    fn publish(&mut self) {
        let (rate, _) = self.rate.tick(self.asm.stats.chunks);
        let mut s = self.status.lock();
        s.units_per_sec = rate;
        s.stats = serde_json::to_value(&self.asm.stats).unwrap_or(Value::Null);
    }

    fn stopped(&mut self) {
        let mut s = self.status.lock();
        s.running = false;
        s.units_per_sec = 0.0;
        s.stats = serde_json::to_value(&self.asm.stats).unwrap_or(Value::Null);
    }
}
