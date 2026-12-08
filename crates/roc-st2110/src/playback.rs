//! File playback for ST 2110 senders (source `playback`).
//!
//! A GStreamer pipeline decodes the file (NVDEC when available), scales it to
//! the sender's raster and rate (50p → 50i with real fields), and hands frames
//! to the sender's queue. The transmit thread sets the pace: the video sink
//! waits while two frames are queued, the audio sink while ~30 ms are
//! buffered, so playback never drifts and nothing is dropped.
//!
//! Sinks are async=false: a file without sound must not hold the pipeline
//! in preroll waiting for an audio buffer that never comes.
//!
//! One player per sender device, steered through [`command`]; the last play
//! request is remembered so a sender restart (format change) carries on.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSink;
use parking_lot::Mutex;
use serde::Serialize;

use crate::format::VideoFormat;
use crate::tap::AudioRing;
use crate::tx::{black_frame, FrameQueue, FrameRef};

/// A file in the playlist.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Item {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub enum Cmd {
    /// Play `items` from `index`; `looping` repeats the list.
    Play { items: Vec<Item>, index: usize, looping: bool },
    Pause,
    Resume,
    Stop,
    Next,
    /// Jump to item `index` of the current list.
    Jump(usize),
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    /// `stopped`, `playing`, `paused` or `error`.
    pub state: &'static str,
    pub items: Vec<Item>,
    pub index: Option<usize>,
    pub looping: bool,
    pub position_s: Option<f64>,
    pub duration_s: Option<f64>,
    pub error: Option<String>,
    /// Sender format, e.g. `1080i50 10-bit 4:2:2`.
    pub format: String,
}

struct Handle {
    tx: Sender<Cmd>,
    status: Arc<Mutex<Status>>,
}

static PLAYERS: LazyLock<Mutex<HashMap<u32, Handle>>> = LazyLock::new(Default::default);
/// Last play request per sender (survives sender restarts).
static WANTED: LazyLock<Mutex<HashMap<u32, Wanted>>> = LazyLock::new(Default::default);
/// Audio rings of the senders' audio streams.
static AUDIO: LazyLock<Mutex<HashMap<u32, AudioRing>>> = LazyLock::new(Default::default);

#[derive(Clone, Debug)]
struct Wanted {
    items: Vec<Item>,
    index: usize,
    looping: bool,
    paused: bool,
}

/// Send a command to sender `sender`'s player.
pub fn command(sender: u32, cmd: Cmd) -> Result<(), String> {
    let players = PLAYERS.lock();
    let h = players.get(&sender).ok_or_else(|| format!("sender {sender} is not a running playback sender"))?;
    h.tx.send(cmd).map_err(|_| "player stopped".to_string())
}

pub fn status(sender: u32) -> Option<Status> {
    PLAYERS.lock().get(&sender).map(|h| h.status.lock().clone())
}

/// Play `items` on sender `sender` now if its player runs, else as soon as it
/// starts (e.g. a playlist restored after an engine restart).
pub fn restore(sender: u32, items: Vec<Item>, index: usize, looping: bool, paused: bool) {
    if items.is_empty() {
        return;
    }
    let index = index.min(items.len() - 1);
    if let Some(h) = PLAYERS.lock().get(&sender) {
        let _ = h.tx.send(Cmd::Play { items, index, looping });
        if paused {
            let _ = h.tx.send(Cmd::Pause);
        }
        return;
    }
    WANTED.lock().insert(sender, Wanted { items, index, looping, paused });
}

/// Sender devices with a running player.
pub fn senders() -> Vec<u32> {
    let mut v: Vec<u32> = PLAYERS.lock().keys().copied().collect();
    v.sort();
    v
}

/// The audio stream of playback sender `sender` (L24, `channels`; the file's
/// stereo on 1–2). Unregistered when the guard drops.
pub fn audio(sender: u32, channels: u16) -> (AudioRing, AudioGuard) {
    let ring = AudioRing::new(channels);
    AUDIO.lock().insert(sender, ring.clone());
    tracing::info!(sender, channels, "ST 2110 playback: audio stream attached");
    (ring, AudioGuard(sender))
}

pub struct AudioGuard(u32);

impl Drop for AudioGuard {
    fn drop(&mut self) {
        AUDIO.lock().remove(&self.0);
    }
}

/// A running player. Dropping it stops playback.
pub struct Player {
    sender: u32,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        PLAYERS.lock().remove(&self.sender);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Player {
    pub fn start(sender: u32, fmt: &VideoFormat) -> Result<(Player, FrameQueue)> {
        gst::init().context("gstreamer::init")?;
        let queue = FrameQueue::default();
        queue.push(black_frame(fmt));
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(Status { state: "stopped", format: fmt.describe(), ..Default::default() }));
        let stop = Arc::new(AtomicBool::new(false));
        PLAYERS.lock().insert(sender, Handle { tx: tx.clone(), status: status.clone() });
        if let Some(w) = WANTED.lock().get(&sender).cloned() {
            let _ = tx.send(Cmd::Play { items: w.items, index: w.index, looping: w.looping });
            if w.paused {
                let _ = tx.send(Cmd::Pause);
            }
        }
        let thread = {
            let (q, fmt, stop) = (queue.clone(), fmt.clone(), stop.clone());
            std::thread::Builder::new()
                .name(format!("st2110-play{sender}"))
                .spawn(move || control(sender, fmt, q, rx, status, stop))?
        };
        Ok((Player { sender, stop, thread: Some(thread) }, queue))
    }
}

/// GStreamer description for `path` → the sender's format.
fn describe(path: &str, fmt: &VideoFormat) -> String {
    let path = path.replace('\\', "\\\\").replace('"', "\\\"");
    // Interlaced out: make progressive frames at the field rate, then weave
    // pairs into fields (top field first).
    let (rate, weave) = if fmt.interlaced {
        (format!("{}/{}", fmt.rate_num * 2, fmt.rate_den), "! interlace top-field-first=true field-pattern=1:1 ")
    } else {
        (format!("{}/{}", fmt.rate_num, fmt.rate_den), "")
    };
    format!(
        "filesrc location=\"{path}\" ! decodebin3 name=d \
         d. ! queue max-size-time=2000000000 max-size-buffers=0 max-size-bytes=0 \
            ! videoconvert ! deinterlace mode=auto fields=all ! videoscale add-borders=true ! videorate \
            ! video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1,framerate={rate} {weave}\
            ! videoconvert ! {caps} ! appsink name=vsink sync=false async=false max-buffers=2 \
         d. ! queue max-size-time=2000000000 max-size-buffers=0 max-size-bytes=0 \
            ! audioconvert ! audioresample \
            ! audio/x-raw,format=S32LE,rate=48000,channels=2,layout=interleaved \
            ! appsink name=asink sync=false async=false max-buffers=16",
        w = fmt.width,
        h = fmt.height,
        caps = fmt.caps(),
    )
}

/// Stereo S32LE → 8-channel S32LE frames (the file on 1–2).
fn stereo_to_8ch(stereo: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(stereo.len() * 4);
    for f in stereo.chunks_exact(8) {
        out.extend_from_slice(f);
        out.extend_from_slice(&[0u8; 24]);
    }
    out
}

/// A pipeline playing one file.
struct Playing {
    pipeline: gst::Pipeline,
    /// The picture ended: the item is done (a file without sound never
    /// brings the pipeline to EOS, its audio branch stays unlinked).
    video_eos: Arc<AtomicBool>,
    /// Set before tearing down, so sinks blocked on back-pressure let go.
    flushing: Arc<AtomicBool>,
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.flushing.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn launch(sender: u32, item: &Item, fmt: &VideoFormat, queue: &FrameQueue) -> Result<Playing> {
    let desc = describe(&item.path.to_string_lossy(), fmt);
    let pipeline = gst::parse::launch(&desc)
        .with_context(|| format!("playback {sender}: {desc}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let flushing = Arc::new(AtomicBool::new(false));
    let vsink = pipeline
        .by_name("vsink")
        .and_then(|e| e.downcast::<AppSink>().ok())
        .ok_or_else(|| anyhow!("no video sink"))?;
    let asink = pipeline
        .by_name("asink")
        .and_then(|e| e.downcast::<AppSink>().ok())
        .ok_or_else(|| anyhow!("no audio sink"))?;
    let need = fmt.frame_bytes();
    let video_eos = Arc::new(AtomicBool::new(false));
    {
        let (q, fl) = (queue.clone(), flushing.clone());
        let eos = video_eos.clone();
        vsink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .eos(move |_| eos.store(true, Ordering::Relaxed))
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let Some(buf) = sample.buffer() else { return Ok(gst::FlowSuccess::Ok) };
                    let Ok(map) = buf.map_readable() else { return Ok(gst::FlowSuccess::Ok) };
                    if map.len() < need {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    // Paced by the transmit thread taking frames.
                    while q.len() >= 2 {
                        if fl.load(Ordering::Relaxed) {
                            return Err(gst::FlowError::Flushing);
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    q.push(Arc::new(map[..need].to_vec()) as FrameRef);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }
    {
        let fl = flushing.clone();
        let mut logged = false;
        asink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let Some(buf) = sample.buffer() else { return Ok(gst::FlowSuccess::Ok) };
                    let Ok(map) = buf.map_readable() else { return Ok(gst::FlowSuccess::Ok) };
                    let ring = AUDIO.lock().get(&sender).cloned();
                    if !logged {
                        logged = true;
                        tracing::info!(sender, bytes = map.len(), attached = ring.is_some(), "ST 2110 playback: first audio buffer");
                    }
                    let Some(ring) = ring else {
                        return Ok(gst::FlowSuccess::Ok); // no audio stream: drop
                    };
                    // Stay ahead of the transmit thread but under the ring's
                    // trim level (40 ms): wait until the whole chunk fits.
                    let frames = map.len() / 8;
                    while ring.buffered_frames() > 0 && ring.buffered_frames() + frames > AudioRing::MAX_FRAMES {
                        if fl.load(Ordering::Relaxed) {
                            return Err(gst::FlowError::Flushing);
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    ring.push_s32le_8ch(&stereo_to_8ch(&map));
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| anyhow!("{}: won't start: {e}", item.name))?;
    Ok(Playing { pipeline, video_eos, flushing })
}

fn control(
    sender: u32,
    fmt: VideoFormat,
    queue: FrameQueue,
    rx: Receiver<Cmd>,
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
) {
    let mut playing: Option<Playing> = None;
    let mut want: Option<Wanted> = None;
    let mut error: Option<String> = None;
    let set_wanted = |w: &Option<Wanted>| match w {
        Some(w) => {
            WANTED.lock().insert(sender, w.clone());
        }
        None => {
            WANTED.lock().remove(&sender);
        }
    };
    // Start item `w.index` (skipping files that fail); None when nothing can play.
    let start = |w: &mut Wanted, error: &mut Option<String>| -> Option<Playing> {
        for _ in 0..w.items.len() {
            let item = w.items[w.index].clone();
            match launch(sender, &item, &fmt, &queue) {
                Ok(p) => {
                    if w.paused {
                        let _ = p.pipeline.set_state(gst::State::Paused);
                    }
                    *error = None;
                    tracing::info!(sender, file = %item.name, "ST 2110 playback: playing");
                    return Some(p);
                }
                Err(e) => {
                    tracing::warn!(sender, file = %item.name, error = %format!("{e:#}"), "ST 2110 playback: can't play");
                    *error = Some(format!("{}: {e:#}", item.name));
                    w.index = (w.index + 1) % w.items.len();
                }
            }
        }
        None
    };
    while !stop.load(Ordering::Relaxed) {
        let cmd = rx.recv_timeout(Duration::from_millis(200));
        let mut restart = false;
        let got_cmd = cmd.is_ok();
        match cmd {
            Ok(Cmd::Play { items, index, looping }) => {
                if items.is_empty() {
                    want = None;
                    playing = None;
                    queue.push(black_frame(&fmt));
                } else {
                    let index = index.min(items.len() - 1);
                    want = Some(Wanted { items, index, looping, paused: false });
                    restart = true;
                }
            }
            Ok(Cmd::Jump(i)) => {
                if let Some(w) = want.as_mut().filter(|w| i < w.items.len()) {
                    w.index = i;
                    w.paused = false;
                    restart = true;
                }
            }
            Ok(Cmd::Next) => {
                if let Some(w) = want.as_mut() {
                    w.index = (w.index + 1) % w.items.len();
                    w.paused = false;
                    restart = true;
                }
            }
            Ok(Cmd::Pause) => {
                if let (Some(w), Some(p)) = (want.as_mut(), playing.as_ref()) {
                    w.paused = true;
                    let _ = p.pipeline.set_state(gst::State::Paused);
                }
            }
            Ok(Cmd::Resume) => {
                if let Some(w) = want.as_mut() {
                    w.paused = false;
                    match playing.as_ref() {
                        Some(p) => {
                            let _ = p.pipeline.set_state(gst::State::Playing);
                        }
                        None => restart = true,
                    }
                }
            }
            Ok(Cmd::Stop) => {
                want = None;
                playing = None;
                error = None;
                queue.push(black_frame(&fmt));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if restart {
            playing = None;
            if let Some(w) = want.as_mut() {
                playing = start(w, &mut error);
            }
            set_wanted(&want);
        } else if got_cmd {
            set_wanted(&want);
        }

        // End of file / errors.
        let mut ended = playing.as_ref().is_some_and(|p| p.video_eos.load(Ordering::Relaxed));
        if let Some(p) = playing.as_ref() {
            if let Some(bus) = p.pipeline.bus() {
                while let Some(msg) = bus.pop() {
                    match msg.view() {
                        gst::MessageView::Eos(_) => ended = true,
                        gst::MessageView::Error(e) => {
                            error = Some(format!("{}", e.error()));
                            tracing::warn!(sender, error = %e.error(), debug = ?e.debug(), "ST 2110 playback error");
                            ended = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        if ended {
            playing = None;
            if let Some(w) = want.as_mut() {
                let last = w.index + 1 >= w.items.len();
                if last && !w.looping {
                    // End of the list: hold the last frame.
                    tracing::info!(sender, "ST 2110 playback: end of list");
                    want = None;
                } else {
                    w.index = (w.index + 1) % w.items.len();
                    playing = start(w, &mut error);
                }
            }
            set_wanted(&want);
        }

        // Status.
        let (position_s, duration_s) = playing
            .as_ref()
            .map(|p| {
                let pos = p.pipeline.query_position::<gst::ClockTime>().map(|t| t.nseconds() as f64 / 1e9);
                let dur = p.pipeline.query_duration::<gst::ClockTime>().map(|t| t.nseconds() as f64 / 1e9);
                (pos, dur)
            })
            .unwrap_or((None, None));
        let mut st = status.lock();
        st.state = match (&want, &playing) {
            (Some(w), Some(_)) if w.paused => "paused",
            (Some(_), Some(_)) => "playing",
            _ if error.is_some() => "error",
            _ => "stopped",
        };
        st.items = want.as_ref().map(|w| w.items.clone()).unwrap_or_default();
        st.index = want.as_ref().map(|w| w.index);
        st.looping = want.as_ref().is_some_and(|w| w.looping);
        st.position_s = position_s;
        st.duration_s = duration_s;
        st.error = error.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_lands_on_channels_one_and_two() {
        let stereo: Vec<u8> = (0u8..16).collect(); // two stereo frames
        let out = stereo_to_8ch(&stereo);
        assert_eq!(out.len(), 64);
        assert_eq!(&out[0..8], &stereo[0..8]);
        assert!(out[8..32].iter().all(|b| *b == 0));
        assert_eq!(&out[32..40], &stereo[8..16]);
    }

    #[test]
    fn interlaced_output_weaves_fields_at_double_rate() {
        let fmt = crate::format::parse_fmtp(
            "sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=25; depth=10; interlace",
        )
        .unwrap();
        let d = describe("/media/a b.mp4", &fmt);
        assert!(d.contains("framerate=50/1 ! interlace"), "{d}");
        assert!(d.contains("location=\"/media/a b.mp4\""));
        let p = crate::format::parse_fmtp(
            "sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=50; depth=10",
        )
        .unwrap();
        assert!(!describe("x", &p).contains("interlace top"));
    }
}
