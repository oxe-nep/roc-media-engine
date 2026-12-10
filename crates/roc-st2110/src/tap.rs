//! The media bus: streams that senders (and other modules) can subscribe to.
//!
//! A stream is what an ST 2110 receiver gets (`in:N`) or what a module
//! produces (`module:ID`, e.g. an MXL source). Publishers offer every video
//! frame and audio chunk of their stream here; a subscriber gets a shared
//! reference to each frame (video is already in wire format) and the audio
//! converted back to L24. No subscriber, no copy.
//!
//! Audio on the bus is interleaved S32LE, 8 channels, 48 kHz (what the
//! receivers produce).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;

use crate::format::VideoFormat;
use crate::tx::{AudioSource, FrameQueue};

/// A stream on the bus.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StreamId {
    /// What ST 2110 receiver device N gets.
    Input(u32),
    /// What module `id` produces.
    Module(String),
}

impl StreamId {
    /// `in:N` or `module:ID`.
    pub fn parse(s: &str) -> Option<StreamId> {
        let s = s.trim();
        if let Some(n) = s.strip_prefix("in:") {
            return n.trim().parse().ok().map(StreamId::Input);
        }
        let id = s.strip_prefix("module:")?.trim();
        crate::module::valid_id(id).then(|| StreamId::Module(id.to_string()))
    }
}

impl std::fmt::Display for StreamId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamId::Input(n) => write!(f, "in:{n}"),
            StreamId::Module(id) => write!(f, "module:{id}"),
        }
    }
}

struct VideoTap {
    stream: StreamId,
    fmt: VideoFormat,
    /// The subscriber's queue (also identifies the tap).
    queue: FrameQueue,
    /// Through the sender's delay instead of straight into `queue`.
    delay: Option<crate::delay::VideoIn>,
}

struct AudioTap {
    stream: StreamId,
    /// Follow the timecode output's input (`stream` is its default).
    follow_tc: bool,
    ring: AudioRing,
    delay: Option<crate::delay::AudioIn>,
}

static VIDEO: LazyLock<Mutex<Vec<VideoTap>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static AUDIO: LazyLock<Mutex<Vec<AudioTap>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// Every frame of a stream, whatever its format (processing modules).
struct AnyVideoTap {
    id: u64,
    stream: StreamId,
    tx: SyncSender<(VideoFormat, crate::tx::FrameRef)>,
}

/// Every audio chunk of a stream as it comes (S32LE, 8 channels).
struct RawAudioTap {
    id: u64,
    stream: StreamId,
    tx: SyncSender<Vec<u8>>,
}

static ANY_VIDEO: LazyLock<Mutex<Vec<AnyVideoTap>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static RAW_AUDIO: LazyLock<Mutex<Vec<RawAudioTap>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static NEXT_TAP: AtomicU64 = AtomicU64::new(1);

/// Last video format published on each module stream.
static MODULE_FORMATS: LazyLock<Mutex<HashMap<String, VideoFormat>>> = LazyLock::new(Default::default);

/// Removes its tap when dropped.
pub enum TapGuard {
    Video(FrameQueue),
    Audio(AudioRing),
    AnyVideo(u64),
    RawAudio(u64),
}

impl Drop for TapGuard {
    fn drop(&mut self) {
        match self {
            TapGuard::Video(q) => VIDEO.lock().retain(|t| !t.queue.same(q)),
            TapGuard::Audio(r) => AUDIO
                .lock()
                .retain(|t| !Arc::ptr_eq(&t.ring.inner, &r.inner)),
            TapGuard::AnyVideo(id) => ANY_VIDEO.lock().retain(|t| t.id != *id),
            TapGuard::RawAudio(id) => RAW_AUDIO.lock().retain(|t| t.id != *id),
        }
    }
}

/// Frames of `stream` that match `fmt` (others are ignored, so a differently
/// formatted stream shows as a frozen / black picture), through sender
/// `delay_of`'s delay ([`crate::delay`]) if given.
pub fn subscribe_video(stream: StreamId, fmt: &VideoFormat, delay_of: Option<u32>) -> (FrameQueue, TapGuard) {
    let queue = FrameQueue::default();
    VIDEO.lock().push(VideoTap {
        stream,
        fmt: fmt.clone(),
        queue: queue.clone(),
        delay: delay_of.map(|sender| crate::delay::video(sender, queue.clone())),
    });
    (queue.clone(), TapGuard::Video(queue))
}

/// Audio of `stream` as L24 with `channels` channels, through sender
/// `delay_of`'s delay if given.
pub fn subscribe_audio(stream: StreamId, channels: u16, delay_of: Option<u32>) -> (AudioRing, TapGuard) {
    let ring = AudioRing::new(channels);
    AUDIO.lock().push(AudioTap {
        stream,
        follow_tc: false,
        ring: ring.clone(),
        delay: delay_of.map(|sender| crate::delay::audio(sender, ring.clone())),
    });
    (ring.clone(), TapGuard::Audio(ring))
}

/// Every frame of `stream` with its format, whatever the format (for
/// processing modules). Up to `depth` frames wait; more are dropped.
pub fn subscribe_video_any(stream: StreamId, depth: usize) -> (Receiver<(VideoFormat, crate::tx::FrameRef)>, TapGuard) {
    let (tx, rx) = sync_channel(depth.max(1));
    let id = NEXT_TAP.fetch_add(1, Ordering::Relaxed);
    ANY_VIDEO.lock().push(AnyVideoTap { id, stream, tx });
    (rx, TapGuard::AnyVideo(id))
}

/// Every audio chunk of `stream` as it comes (interleaved S32LE, 8
/// channels, 48 kHz). Up to `depth` chunks wait; more are dropped.
pub fn subscribe_audio_raw(stream: StreamId, depth: usize) -> (Receiver<Vec<u8>>, TapGuard) {
    let (tx, rx) = sync_channel(depth.max(1));
    let id = NEXT_TAP.fetch_add(1, Ordering::Relaxed);
    RAW_AUDIO.lock().push(RawAudioTap { id, stream, tx });
    (rx, TapGuard::RawAudio(id))
}

/// A module announces its stream's video format before its first frame
/// (senders playing it switch format right away).
pub fn declare_format(stream: &StreamId, fmt: &VideoFormat) {
    if let StreamId::Module(id) = stream {
        MODULE_FORMATS.lock().insert(id.clone(), fmt.clone());
    }
}

/// Frames of receiver `device` that match `fmt`.
pub fn tap_video(device: u32, fmt: &VideoFormat) -> (FrameQueue, TapGuard) {
    subscribe_video(StreamId::Input(device), fmt, None)
}

/// Like [`tap_video`], through sender `sender`'s delay ([`crate::delay`]).
pub fn tap_video_delayed(device: u32, fmt: &VideoFormat, sender: u32) -> (FrameQueue, TapGuard) {
    subscribe_video(StreamId::Input(device), fmt, Some(sender))
}

/// Like [`tap_audio`], through sender `sender`'s delay.
pub fn tap_audio_delayed(device: u32, channels: u16, sender: u32) -> (AudioRing, TapGuard) {
    subscribe_audio(StreamId::Input(device), channels, Some(sender))
}

/// Audio of receiver `device`, as L24 with `channels` channels.
pub fn tap_audio(device: u32, channels: u16) -> (AudioRing, TapGuard) {
    subscribe_audio(StreamId::Input(device), channels, None)
}

/// Audio of whichever input the timecode output plays (default `device`).
pub fn tap_audio_following_tc(device: u32, channels: u16) -> (AudioRing, TapGuard) {
    let ring = AudioRing::new(channels);
    AUDIO.lock().push(AudioTap {
        stream: StreamId::Input(device),
        follow_tc: true,
        ring: ring.clone(),
        delay: None,
    });
    (ring.clone(), TapGuard::Audio(ring))
}

fn dispatch_video(stream: &StreamId, fmt: &VideoFormat, frame: &crate::tx::FrameRef) {
    for t in ANY_VIDEO.lock().iter().filter(|t| t.stream == *stream) {
        let _ = t.tx.try_send((fmt.clone(), frame.clone()));
    }
    let taps = VIDEO.lock();
    for t in taps.iter().filter(|t| t.stream == *stream && t.fmt.same_raster(fmt)) {
        match &t.delay {
            Some(d) => d.offer(frame.clone()),
            None => t.queue.push(frame.clone()),
        }
    }
}

/// From a receive worker: a frame of `device` was assembled.
pub fn offer_video(device: u32, fmt: &VideoFormat, frame: crate::tx::FrameRef) {
    if (*frame).as_ref().len() < fmt.frame_bytes() {
        return;
    }
    crate::multiview::offer_video(device, fmt, &frame);
    crate::scope::offer(device, fmt, &frame);
    dispatch_video(&StreamId::Input(device), fmt, &frame);
}

/// From a module: a frame of its stream.
pub fn publish_video(stream: &StreamId, fmt: &VideoFormat, frame: crate::tx::FrameRef) {
    if (*frame).as_ref().len() < fmt.frame_bytes() {
        return;
    }
    if let StreamId::Module(id) = stream {
        let mut f = MODULE_FORMATS.lock();
        if f.get(id) != Some(fmt) {
            f.insert(id.clone(), fmt.clone());
        }
    }
    dispatch_video(stream, fmt, &frame);
}

/// Video format last published on `stream` (module streams only).
pub fn stream_format(stream: &StreamId) -> Option<VideoFormat> {
    match stream {
        StreamId::Module(id) => MODULE_FORMATS.lock().get(id).cloned(),
        StreamId::Input(_) => None,
    }
}

/// A module stream ended (its module was removed).
pub fn forget(stream: &StreamId) {
    if let StreamId::Module(id) = stream {
        MODULE_FORMATS.lock().remove(id);
    }
}

/// Does any sender use `device`'s video? (Checked per frame on the receive
/// worker, so the frame is only shared when needed.)
pub fn wants_video(device: u32) -> bool {
    let me = StreamId::Input(device);
    VIDEO.lock().iter().any(|t| t.stream == me)
        || ANY_VIDEO.lock().iter().any(|t| t.stream == me)
        || crate::multiview::wants(device)
        || crate::scope::wants(device)
}

/// Does anyone subscribe to `stream` (video or audio)?
pub fn has_subscribers(stream: &StreamId) -> bool {
    VIDEO.lock().iter().any(|t| t.stream == *stream)
        || AUDIO.lock().iter().any(|t| t.stream == *stream)
        || ANY_VIDEO.lock().iter().any(|t| t.stream == *stream)
        || RAW_AUDIO.lock().iter().any(|t| t.stream == *stream)
}

/// From a receive worker: an audio chunk of `device` (interleaved S32LE, 8 channels).
pub fn offer_audio(device: u32, s32le_8ch: &[u8]) {
    crate::multiview::offer_audio(device, s32le_8ch);
    raw_audio(&StreamId::Input(device), s32le_8ch);
    let taps = AUDIO.lock();
    let tc_input = taps.iter().any(|t| t.follow_tc).then(|| crate::tc_burn::control().input);
    for t in taps.iter().filter(|t| {
        let want = match (&t.stream, t.follow_tc) {
            (StreamId::Input(d), true) => tc_input.flatten().unwrap_or(*d),
            (StreamId::Input(d), false) => *d,
            (StreamId::Module(_), _) => return false,
        };
        want == device
    }) {
        match &t.delay {
            Some(d) => d.offer(s32le_8ch),
            None => t.ring.push_s32le_8ch(s32le_8ch),
        }
    }
}

/// From a module: an audio chunk of its stream (interleaved S32LE, 8 channels).
pub fn publish_audio(stream: &StreamId, s32le_8ch: &[u8]) {
    raw_audio(stream, s32le_8ch);
    let taps = AUDIO.lock();
    for t in taps.iter().filter(|t| t.stream == *stream) {
        match &t.delay {
            Some(d) => d.offer(s32le_8ch),
            None => t.ring.push_s32le_8ch(s32le_8ch),
        }
    }
}

fn raw_audio(stream: &StreamId, s32le_8ch: &[u8]) {
    let taps = RAW_AUDIO.lock();
    for t in taps.iter().filter(|t| t.stream == *stream) {
        let _ = t.tx.try_send(s32le_8ch.to_vec());
    }
}

/// Audio handed from a receive worker to the transmit thread, with level
/// control: it starts playing once 10 ms are buffered, trims back to 20 ms
/// if it grows past 40 ms, and plays silence (and re-buffers) on underrun.
#[derive(Clone)]
pub struct AudioRing {
    inner: Arc<Mutex<RingInner>>,
    channels: usize,
}

struct RingInner {
    bytes: VecDeque<u8>,
    playing: bool,
    underruns: u64,
}

const FRAME_S32_8CH: usize = 32;

impl AudioRing {
    const START: usize = 480; // 10 ms
    const HIGH: usize = 1920; // 40 ms
    /// Most a producer that paces itself should keep buffered (below HIGH).
    pub const MAX_FRAMES: usize = 1800;
    const TRIM_TO: usize = 960; // 20 ms

    pub fn new(channels: u16) -> Self {
        AudioRing {
            inner: Arc::new(Mutex::new(RingInner {
                bytes: VecDeque::new(),
                playing: false,
                underruns: 0,
            })),
            channels: channels as usize,
        }
    }

    fn frame_bytes(&self) -> usize {
        self.channels * 3
    }

    pub fn underruns(&self) -> u64 {
        self.inner.lock().underruns
    }

    /// Frames buffered and not yet played.
    pub fn buffered_frames(&self) -> usize {
        self.inner.lock().bytes.len() / self.frame_bytes()
    }

    pub(crate) fn push_s32le_8ch(&self, chunk: &[u8]) {
        let fb = self.frame_bytes();
        let mut out = Vec::with_capacity(chunk.len() / FRAME_S32_8CH * fb);
        for frame in chunk.chunks_exact(FRAME_S32_8CH) {
            for ch in 0..self.channels {
                if ch < 8 {
                    let s = &frame[ch * 4..ch * 4 + 4];
                    out.extend_from_slice(&[s[3], s[2], s[1]]);
                } else {
                    out.extend_from_slice(&[0, 0, 0]);
                }
            }
        }
        let mut r = self.inner.lock();
        r.bytes.extend(out);
        if r.bytes.len() > Self::HIGH * fb {
            let excess = r.bytes.len() - Self::TRIM_TO * fb;
            r.bytes.drain(..excess);
        }
    }
}

impl AudioSource for AudioRing {
    fn fill(&mut self, _first_sample: u64, out: &mut [u8]) {
        let fb = self.frame_bytes();
        let mut r = self.inner.lock();
        if !r.playing && r.bytes.len() >= Self::START * fb {
            r.playing = true;
        }
        if r.playing && r.bytes.len() >= out.len() {
            let n = out.len();
            for (o, b) in out.iter_mut().zip(r.bytes.drain(..n)) {
                *o = b;
            }
            return;
        }
        if r.playing {
            r.playing = false;
            r.underruns += 1;
        }
        out.fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_ring_converts_buffers_and_recovers() {
        let mut ring = AudioRing::new(16);
        // One S32LE 8 ch frame: channel 0 = 0x11223344.
        let mut frame = [0u8; 32];
        frame[0..4].copy_from_slice(&0x1122_3344i32.to_le_bytes());
        let chunk: Vec<u8> = frame.iter().copied().cycle().take(32 * 480).collect();
        let mut out = vec![0xffu8; 16 * 3 * 6];
        ring.fill(0, &mut out);
        assert!(
            out.iter().all(|b| *b == 0),
            "silent until something arrives"
        );
        ring.push_s32le_8ch(&chunk); // 10 ms: starts
        ring.fill(0, &mut out);
        assert_eq!(&out[0..3], &[0x11, 0x22, 0x33]);
        assert_eq!(&out[3..6], &[0, 0, 0]);
        assert_eq!(&out[24..48], &[0u8; 24][..], "channels 9-16 silent");
        // Too much: trimmed.
        for _ in 0..10 {
            ring.push_s32le_8ch(&chunk);
        }
        assert!(ring.inner.lock().bytes.len() <= AudioRing::HIGH * 48);
    }

    #[test]
    fn video_tap_only_for_its_device_and_format() {
        let fmt = crate::format::parse_fmtp(
            "sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=50; depth=10",
        )
        .unwrap();
        let other = crate::format::parse_fmtp(
            "sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=25; depth=10; interlace",
        )
        .unwrap();
        let (mut q, guard) = tap_video(901, &fmt);
        let data: crate::tx::FrameRef = Arc::new(vec![7u8; fmt.frame_bytes()]);
        assert!(wants_video(901) && !wants_video(902));
        offer_video(902, &fmt, data.clone());
        offer_video(901, &other, data.clone());
        use crate::tx::VideoSource;
        assert!(q.next_frame().is_none());
        offer_video(901, &fmt, data.clone());
        assert_eq!(q.next_frame().map(|f| (*f).as_ref()[0]), Some(7));
        drop(guard);
        assert!(!wants_video(901));
        offer_video(901, &fmt, data);
        assert!(
            q.next_frame().is_none(),
            "untapped after the guard is dropped"
        );
    }
}
