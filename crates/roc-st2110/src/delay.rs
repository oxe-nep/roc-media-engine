//! Video delay for senders that play out an input (`channel:N`): up to 10 s,
//! audio follows.
//!
//! The receive worker timestamps every frame and audio chunk as it hands it
//! over (the same moment an undelayed tap would pass it on), and the sender's
//! delay thread releases each one when it is that old. Video and audio keep
//! the offset they have on the wire.
//!
//! Frames are copied into the delay's own recycled buffers right away, so
//! the receive buffer goes back to its pool (holding 500 of them would make
//! the receive worker allocate a fresh 5 MB buffer per frame). With delay 0
//! frames pass straight through, uncopied, so the delay can be changed live.
//! A longer delay holds the picture (and mutes) until the buffer has filled;
//! a shorter one jumps ahead.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;

use crate::tap::AudioRing;
use crate::tx::{FrameQueue, FrameRef};

pub const MAX_DELAY_MS: u64 = 10_000;
/// Kept beyond the delay before the oldest is dropped (input faster than expected, delay just lowered).
const SLACK: Duration = Duration::from_millis(500);
/// Frames waiting between the receive worker and the delay thread.
const HANDOVER: usize = 16;
/// One S32LE 8-channel audio frame.
const AUDIO_FRAME: usize = 32;

static DELAYS: LazyLock<Mutex<HashMap<u32, Arc<AtomicU64>>>> = LazyLock::new(Default::default);
static STATUS: LazyLock<Mutex<HashMap<u32, DelayStatus>>> = LazyLock::new(Default::default);

/// What the delay of one sender is doing.
#[derive(Clone, Debug, Default, Serialize)]
pub struct DelayStatus {
    pub delay_ms: u64,
    /// How far back the buffer reaches (video), ms.
    pub buffered_ms: u64,
    /// Buffered less than the delay: the output holds its last picture.
    pub filling: bool,
    /// Frames dropped at the handover (delay thread too slow).
    pub dropped: u64,
}

fn handle(sender: u32) -> Arc<AtomicU64> {
    DELAYS.lock().entry(sender).or_insert_with(|| Arc::new(AtomicU64::new(0))).clone()
}

/// Delay of sender device `sender` (input sources only), taking effect at once.
pub fn set_sender_delay(sender: u32, ms: u64) {
    handle(sender).store(ms.min(MAX_DELAY_MS), Ordering::Relaxed);
}

pub fn sender_delay(sender: u32) -> u64 {
    handle(sender).load(Ordering::Relaxed)
}

/// Status of sender `sender`'s delay, if it plays out an input.
pub fn status(sender: u32) -> Option<DelayStatus> {
    STATUS.lock().get(&sender).cloned()
}

/* ----------------------------------------------------------------- video */

/// The receive worker's end of a delayed video tap.
pub(crate) struct VideoIn {
    tx: SyncSender<(Instant, FrameRef)>,
    dropped: Arc<AtomicU64>,
}

impl VideoIn {
    pub(crate) fn offer(&self, f: FrameRef) {
        match self.tx.try_send((Instant::now(), f)) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Start sender `sender`'s video delay feeding `out`. It stops when the
/// returned [`VideoIn`] is dropped.
pub(crate) fn video(sender: u32, out: FrameQueue) -> VideoIn {
    let (tx, rx) = sync_channel(HANDOVER);
    let dropped = Arc::new(AtomicU64::new(0));
    let d2 = dropped.clone();
    let delay = handle(sender);
    let spawned = std::thread::Builder::new()
        .name(format!("st2110-delay-v{sender}"))
        .spawn(move || {
            crate::recorder::avoid_reserved_cpus();
            VideoDelay { sender, delay, out, rx, held: VecDeque::new(), spare: Vec::new(), lent: Vec::new(), dropped: d2 }
                .run();
            STATUS.lock().remove(&sender);
        });
    if let Err(e) = spawned {
        tracing::error!(sender, error = %e, "video delay thread failed to start");
    }
    VideoIn { tx, dropped }
}

/// A frame waiting in the delay.
enum Held {
    /// Copied into one of our buffers (recycled once the sender lets go).
    Own(Arc<Vec<u8>>),
    /// Passed through uncopied (delay 0).
    Passed(FrameRef),
}

struct VideoDelay {
    sender: u32,
    delay: Arc<AtomicU64>,
    out: FrameQueue,
    rx: Receiver<(Instant, FrameRef)>,
    /// Arrival time and the frame.
    held: VecDeque<(Instant, Held)>,
    /// Own buffers free for reuse, and those handed to the sender (free again
    /// once it lets go).
    spare: Vec<Arc<Vec<u8>>>,
    lent: Vec<Arc<Vec<u8>>>,
    dropped: Arc<AtomicU64>,
}

impl VideoDelay {
    fn run(mut self) {
        let mut last_status = Instant::now();
        loop {
            let delay = Duration::from_millis(self.delay.load(Ordering::Relaxed));
            // Sleep until the oldest frame is due (or something arrives).
            let wait = match self.held.front() {
                Some((at, _)) => (*at + delay).saturating_duration_since(Instant::now()).min(Duration::from_millis(20)),
                None => Duration::from_millis(20),
            };
            match self.rx.recv_timeout(wait) {
                Ok((at, f)) => self.take(at, f, delay),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            while let Ok((at, f)) = self.rx.try_recv() {
                self.take(at, f, delay);
            }
            self.release(delay);
            if last_status.elapsed() >= Duration::from_millis(250) {
                last_status = Instant::now();
                self.publish(delay);
            }
        }
    }

    fn take(&mut self, at: Instant, f: FrameRef, delay: Duration) {
        let f = if delay.is_zero() { Held::Passed(f) } else { Held::Own(self.copy(&f)) };
        self.held.push_back((at, f));
        // Never more than the delay (plus slack) of pictures.
        let limit = delay + SLACK;
        while self.held.front().is_some_and(|(t, _)| at.duration_since(*t) > limit) {
            self.held.pop_front();
        }
    }

    /// The frame in one of our own buffers.
    fn copy(&mut self, f: &FrameRef) -> Arc<Vec<u8>> {
        let src = (**f).as_ref();
        let mut buf = loop {
            match self.spare.pop() {
                Some(mut b) => {
                    if let Some(v) = Arc::get_mut(&mut b) {
                        if v.len() == src.len() {
                            break b;
                        }
                    }
                }
                None => break Arc::new(vec![0u8; src.len()]),
            }
        };
        Arc::get_mut(&mut buf).expect("unshared buffer").copy_from_slice(src);
        buf
    }

    fn release(&mut self, delay: Duration) {
        let now = Instant::now();
        while self.held.front().is_some_and(|(at, _)| *at + delay <= now) {
            match self.held.pop_front().expect("front checked").1 {
                Held::Own(b) => {
                    self.out.push(b.clone());
                    self.lent.push(b);
                }
                Held::Passed(f) => self.out.push(f),
            }
        }
        self.reclaim();
    }

    /// Buffers the sender has let go of become spares; spares beyond a few
    /// (a lowered delay, or delay 0 passing frames through) are freed.
    fn reclaim(&mut self) {
        let mut i = 0;
        while i < self.lent.len() {
            if Arc::strong_count(&self.lent[i]) == 1 {
                self.spare.push(self.lent.swap_remove(i));
            } else {
                i += 1;
            }
        }
        self.spare.truncate(8);
    }

    fn publish(&self, delay: Duration) {
        let buffered = self.held.front().map(|(t, _)| t.elapsed()).unwrap_or_default();
        STATUS.lock().insert(
            self.sender,
            DelayStatus {
                delay_ms: delay.as_millis() as u64,
                buffered_ms: buffered.as_millis() as u64,
                filling: !delay.is_zero() && buffered + Duration::from_millis(40) < delay,
                dropped: self.dropped.load(Ordering::Relaxed),
            },
        );
    }
}

/* ----------------------------------------------------------------- audio */

/// Audio waiting to be played, as handed over: S32LE 8-channel bytes and
/// (arrival, length) marks.
#[derive(Default)]
pub(crate) struct AudioBuf {
    bytes: VecDeque<u8>,
    marks: VecDeque<(Instant, usize)>,
}

/// The receive worker's end of a delayed audio tap.
#[derive(Clone)]
pub(crate) struct AudioIn {
    buf: Arc<Mutex<AudioBuf>>,
}

impl AudioIn {
    pub(crate) fn offer(&self, s32le_8ch: &[u8]) {
        let mut b = self.buf.lock();
        b.bytes.extend(s32le_8ch);
        b.marks.push_back((Instant::now(), s32le_8ch.len()));
    }

}

/// Start sender `sender`'s audio delay feeding `out`. It stops once every
/// [`AudioIn`] clone is dropped.
pub(crate) fn audio(sender: u32, out: AudioRing) -> AudioIn {
    let buf: Arc<Mutex<AudioBuf>> = Arc::default();
    let b2 = buf.clone();
    let delay = handle(sender);
    let spawned = std::thread::Builder::new().name(format!("st2110-delay-a{sender}")).spawn(move || {
        crate::recorder::avoid_reserved_cpus();
        let mut chunk = Vec::new();
        // Ours plus the tap's: when only ours is left, the tap is gone.
        while Arc::strong_count(&b2) > 1 {
            std::thread::sleep(Duration::from_millis(2));
            let delay = Duration::from_millis(delay.load(Ordering::Relaxed));
            release_audio(&b2, delay, Instant::now(), &mut chunk);
            if !chunk.is_empty() {
                out.push_s32le_8ch(&chunk);
            }
        }
    });
    if let Err(e) = spawned {
        tracing::error!(sender, error = %e, "audio delay thread failed to start");
    }
    AudioIn { buf }
}

/// Move the audio due at `now` into `chunk` (cleared first); drop what is
/// older than the delay plus slack.
fn release_audio(buf: &Mutex<AudioBuf>, delay: Duration, now: Instant, chunk: &mut Vec<u8>) {
    chunk.clear();
    let mut b = buf.lock();
    let limit = delay + SLACK;
    while let Some(&(at, len)) = b.marks.front() {
        let age = now.saturating_duration_since(at);
        if age > limit {
            b.marks.pop_front();
            b.bytes.drain(..len);
        } else if age >= delay {
            b.marks.pop_front();
            chunk.extend(b.bytes.drain(..len));
        } else {
            break;
        }
    }
    debug_assert_eq!(chunk.len() % AUDIO_FRAME, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_is_released_after_the_delay() {
        let buf = Mutex::new(AudioBuf::default());
        let t0 = Instant::now();
        {
            let mut b = buf.lock();
            for i in 0..10u8 {
                b.bytes.extend([i; AUDIO_FRAME]);
                b.marks.push_back((t0 + Duration::from_millis(i as u64 * 10), AUDIO_FRAME));
            }
        }
        let mut out = Vec::new();
        let d = Duration::from_millis(100);
        release_audio(&buf, d, t0 + Duration::from_millis(99), &mut out);
        assert!(out.is_empty(), "nothing is 100 ms old yet");
        release_audio(&buf, d, t0 + Duration::from_millis(125), &mut out);
        assert_eq!(out.len(), 3 * AUDIO_FRAME, "chunks 0, 1 and 2");
        assert_eq!((out[0], out[AUDIO_FRAME], out[2 * AUDIO_FRAME]), (0, 1, 2));
        // Far behind (delay lowered): the stale part is dropped, the rest played.
        release_audio(&buf, Duration::ZERO, t0 + Duration::from_millis(570), &mut out);
        assert_eq!(out.first(), Some(&7), "chunks 3-6 are older than the slack");
        assert_eq!(out.len(), 3 * AUDIO_FRAME);
    }

    #[test]
    fn delay_is_clamped() {
        set_sender_delay(9999, 60_000);
        assert_eq!(sender_delay(9999), MAX_DELAY_MS);
    }
}
