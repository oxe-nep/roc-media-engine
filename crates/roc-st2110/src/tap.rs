//! Pass-through taps: a sender can play out what an ST 2110 receiver gets.
//!
//! The receive workers offer every assembled video frame and audio chunk of
//! device N here; when a sender has tapped device N it gets a copy (video:
//! the frame as-is, it is already in wire format; audio: back to L24). No
//! tap, no copy.

use std::collections::VecDeque;
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;

use crate::format::VideoFormat;
use crate::tx::{AudioSource, FrameQueue};

struct VideoTap {
    device: u32,
    fmt: VideoFormat,
    /// The sender's queue (also identifies the tap).
    queue: FrameQueue,
    /// Through the sender's delay instead of straight into `queue`.
    delay: Option<crate::delay::VideoIn>,
}

struct AudioTap {
    device: u32,
    /// Follow the timecode output's input (`device` is its default).
    follow_tc: bool,
    ring: AudioRing,
    delay: Option<crate::delay::AudioIn>,
}

static VIDEO: LazyLock<Mutex<Vec<VideoTap>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static AUDIO: LazyLock<Mutex<Vec<AudioTap>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Removes its tap when dropped.
pub enum TapGuard {
    Video(FrameQueue),
    Audio(AudioRing),
}

impl Drop for TapGuard {
    fn drop(&mut self) {
        match self {
            TapGuard::Video(q) => VIDEO.lock().retain(|t| !t.queue.same(q)),
            TapGuard::Audio(r) => AUDIO
                .lock()
                .retain(|t| !Arc::ptr_eq(&t.ring.inner, &r.inner)),
        }
    }
}

/// Frames of receiver `device` that match `fmt` (others are ignored, so a
/// differently formatted input shows as a frozen / black picture).
pub fn tap_video(device: u32, fmt: &VideoFormat) -> (FrameQueue, TapGuard) {
    let queue = FrameQueue::default();
    VIDEO.lock().push(VideoTap {
        device,
        fmt: fmt.clone(),
        queue: queue.clone(),
        delay: None,
    });
    (queue.clone(), TapGuard::Video(queue))
}

/// Like [`tap_video`], through sender `sender`'s delay ([`crate::delay`]).
pub fn tap_video_delayed(device: u32, fmt: &VideoFormat, sender: u32) -> (FrameQueue, TapGuard) {
    let queue = FrameQueue::default();
    VIDEO.lock().push(VideoTap {
        device,
        fmt: fmt.clone(),
        queue: queue.clone(),
        delay: Some(crate::delay::video(sender, queue.clone())),
    });
    (queue.clone(), TapGuard::Video(queue))
}

/// Like [`tap_audio`], through sender `sender`'s delay.
pub fn tap_audio_delayed(device: u32, channels: u16, sender: u32) -> (AudioRing, TapGuard) {
    let ring = AudioRing::new(channels);
    AUDIO.lock().push(AudioTap {
        device,
        follow_tc: false,
        ring: ring.clone(),
        delay: Some(crate::delay::audio(sender, ring.clone())),
    });
    (ring.clone(), TapGuard::Audio(ring))
}

/// Audio of receiver `device`, as L24 with `channels` channels.
pub fn tap_audio(device: u32, channels: u16) -> (AudioRing, TapGuard) {
    let ring = AudioRing::new(channels);
    AUDIO.lock().push(AudioTap {
        device,
        follow_tc: false,
        ring: ring.clone(),
        delay: None,
    });
    (ring.clone(), TapGuard::Audio(ring))
}

/// Audio of whichever input the timecode output plays (default `device`).
pub fn tap_audio_following_tc(device: u32, channels: u16) -> (AudioRing, TapGuard) {
    let ring = AudioRing::new(channels);
    AUDIO.lock().push(AudioTap {
        device,
        follow_tc: true,
        ring: ring.clone(),
        delay: None,
    });
    (ring.clone(), TapGuard::Audio(ring))
}

/// From a receive worker: a frame of `device` was assembled.
pub fn offer_video(device: u32, fmt: &VideoFormat, frame: crate::tx::FrameRef) {
    if (*frame).as_ref().len() < fmt.frame_bytes() {
        return;
    }
    crate::multiview::offer_video(device, fmt, &frame);
    crate::scope::offer(device, fmt, &frame);
    let taps = VIDEO.lock();
    for t in taps.iter().filter(|t| t.device == device && t.fmt.same_raster(fmt)) {
        match &t.delay {
            Some(d) => d.offer(frame.clone()),
            None => t.queue.push(frame.clone()),
        }
    }
}

/// Does any sender use `device`'s video? (Checked per frame on the receive
/// worker, so the frame is only shared when needed.)
pub fn wants_video(device: u32) -> bool {
    VIDEO.lock().iter().any(|t| t.device == device) || crate::multiview::wants(device) || crate::scope::wants(device)
}

/// From a receive worker: an audio chunk of `device` (interleaved S32LE, 8 channels).
pub fn offer_audio(device: u32, s32le_8ch: &[u8]) {
    crate::multiview::offer_audio(device, s32le_8ch);
    let taps = AUDIO.lock();
    let tc_input = taps.iter().any(|t| t.follow_tc).then(|| crate::tc_burn::control().input);
    for t in taps.iter().filter(|t| {
        let want = if t.follow_tc { tc_input.flatten().unwrap_or(t.device) } else { t.device };
        want == device
    }) {
        match &t.delay {
            Some(d) => d.offer(s32le_8ch),
            None => t.ring.push_s32le_8ch(s32le_8ch),
        }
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
