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
//!
//! The `player` module is the same player on the media bus (`module:ID`):
//! there the pipeline clock paces it (sinks sync to it), so one player can
//! feed several outputs. Its playlist lives in the module's config.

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
use serde_json::{json, Value};

use crate::format::VideoFormat;
use crate::tap::{AudioRing, StreamId};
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

/// Whose player: a sender's own, or a `player` module.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Owner {
    Sender(u32),
    Module(String),
}

impl std::fmt::Display for Owner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Owner::Sender(n) => write!(f, "sender {n}"),
            Owner::Module(id) => write!(f, "module {id}"),
        }
    }
}

/// Where a player's media goes.
#[derive(Clone)]
enum Out {
    /// A sender's queue and audio ring; the transmit thread sets the pace.
    Queue(FrameQueue, u32),
    /// The media bus, paced by the pipeline clock.
    Bus(StreamId),
}

impl Out {
    fn black(&self, fmt: &VideoFormat) {
        match self {
            Out::Queue(q, _) => q.push(black_frame(fmt)),
            Out::Bus(s) => crate::tap::publish_video(s, fmt, black_frame(fmt)),
        }
    }
}

static PLAYERS: LazyLock<Mutex<HashMap<Owner, Handle>>> = LazyLock::new(Default::default);
/// Last play request per sender (survives sender restarts).
static WANTED: LazyLock<Mutex<HashMap<Owner, Wanted>>> = LazyLock::new(Default::default);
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
    command_to(&Owner::Sender(sender), cmd).map_err(|_| format!("sender {sender} is not a running playback sender"))
}

/// Send a command to player module `id`.
pub fn command_module(id: &str, cmd: Cmd) -> Result<(), String> {
    command_to(&Owner::Module(id.to_string()), cmd).map_err(|_| format!("`{id}` is not a running player module"))
}

fn command_to(owner: &Owner, cmd: Cmd) -> Result<(), ()> {
    let players = PLAYERS.lock();
    let h = players.get(owner).ok_or(())?;
    h.tx.send(cmd).map_err(|_| ())
}

pub fn status(sender: u32) -> Option<Status> {
    PLAYERS.lock().get(&Owner::Sender(sender)).map(|h| h.status.lock().clone())
}

pub fn status_module(id: &str) -> Option<Status> {
    PLAYERS.lock().get(&Owner::Module(id.to_string())).map(|h| h.status.lock().clone())
}

/// Player module `id`'s playlist as its config keeps it (with the files'
/// paths), or null when it plays nothing.
pub fn module_playlist(id: &str) -> Value {
    let Some(st) = status_module(id) else { return Value::Null };
    if st.items.is_empty() || st.state == "stopped" {
        return Value::Null;
    }
    json!({
        "items": st.items.iter().map(|i| json!({ "id": i.id, "name": i.name, "path": i.path })).collect::<Vec<_>>(),
        "index": st.index.unwrap_or(0),
        "loop": st.looping,
        "paused": st.state == "paused",
    })
}

/// A config's `playlist` (see [`module_playlist`]).
fn playlist_arg(config: &Value) -> Result<Option<Wanted>, String> {
    let p = &config["playlist"];
    if p.is_null() {
        return Ok(None);
    }
    let items = p["items"].as_array().ok_or("`playlist.items` must be a list")?;
    let mut list = Vec::with_capacity(items.len());
    for i in items {
        let path = i["path"].as_str().ok_or("playlist items need a `path`")?;
        list.push(Item {
            id: i["id"].as_str().unwrap_or(path).to_string(),
            name: i["name"].as_str().unwrap_or(path).to_string(),
            path: PathBuf::from(path),
        });
    }
    if list.is_empty() {
        return Ok(None);
    }
    let index = (p["index"].as_u64().unwrap_or(0) as usize).min(list.len() - 1);
    Ok(Some(Wanted { items: list, index, looping: p["loop"].as_bool().unwrap_or(false), paused: p["paused"].as_bool().unwrap_or(false) }))
}

/// Play `items` on sender `sender` now if its player runs, else as soon as it
/// starts (e.g. a playlist restored after an engine restart).
pub fn restore(sender: u32, items: Vec<Item>, index: usize, looping: bool, paused: bool) {
    if items.is_empty() {
        return;
    }
    let index = index.min(items.len() - 1);
    let owner = Owner::Sender(sender);
    if let Some(h) = PLAYERS.lock().get(&owner) {
        let _ = h.tx.send(Cmd::Play { items, index, looping });
        if paused {
            let _ = h.tx.send(Cmd::Pause);
        }
        return;
    }
    WANTED.lock().insert(owner, Wanted { items, index, looping, paused });
}

/// Sender devices with a running player.
pub fn senders() -> Vec<u32> {
    let mut v: Vec<u32> = PLAYERS.lock().keys().filter_map(|o| if let Owner::Sender(n) = o { Some(*n) } else { None }).collect();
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
    owner: Owner,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        PLAYERS.lock().remove(&self.owner);
        if matches!(self.owner, Owner::Module(_)) {
            // A module's playlist is in its config, not here.
            WANTED.lock().remove(&self.owner);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Player {
    /// Sender `sender`'s own player, into the returned queue.
    pub fn start(sender: u32, fmt: &VideoFormat) -> Result<(Player, FrameQueue)> {
        let queue = FrameQueue::default();
        let p = Self::start_with(Owner::Sender(sender), fmt, Out::Queue(queue.clone(), sender))?;
        Ok((p, queue))
    }

    fn start_with(owner: Owner, fmt: &VideoFormat, out: Out) -> Result<Player> {
        gst::init().context("gstreamer::init")?;
        out.black(fmt);
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(Status { state: "stopped", format: fmt.describe(), ..Default::default() }));
        let stop = Arc::new(AtomicBool::new(false));
        PLAYERS.lock().insert(owner.clone(), Handle { tx: tx.clone(), status: status.clone() });
        if let Some(w) = WANTED.lock().get(&owner).cloned() {
            let _ = tx.send(Cmd::Play { items: w.items, index: w.index, looping: w.looping });
            if w.paused {
                let _ = tx.send(Cmd::Pause);
            }
        }
        let name = match &owner {
            Owner::Sender(n) => format!("st2110-play{n}"),
            Owner::Module(id) => format!("play-{id}"),
        };
        let thread = {
            let (owner, fmt, stop) = (owner.clone(), fmt.clone(), stop.clone());
            std::thread::Builder::new().name(name).spawn(move || control(owner, fmt, out, rx, status, stop))?
        };
        Ok(Player { owner, stop, thread: Some(thread) })
    }
}

/// The `player` module: files from the media library onto the bus.
pub struct PlayerModule {
    id: String,
    fmt: VideoFormat,
    _player: Player,
}

impl PlayerModule {
    /// Config: `{"format": "1080i50", "depth"?: 8|10, "playlist"?: {"items":
    /// [{"id", "name", "path"}], "index", "loop", "paused"}}`.
    pub fn check(config: &Value) -> Result<(), String> {
        crate::generator::format_arg(config)?;
        playlist_arg(config).map(|_| ())
    }

    pub fn start(id: &str, config: &Value) -> Result<PlayerModule, String> {
        let fmt = crate::generator::format_arg(config)?;
        let owner = Owner::Module(id.to_string());
        match playlist_arg(config)? {
            Some(w) => WANTED.lock().insert(owner.clone(), w),
            None => WANTED.lock().remove(&owner),
        };
        let player = Player::start_with(owner, &fmt, Out::Bus(StreamId::Module(id.to_string()))).map_err(|e| format!("{e:#}"))?;
        Ok(PlayerModule { id: id.to_string(), fmt, _player: player })
    }
}

impl crate::module::Module for PlayerModule {
    fn status(&self) -> Value {
        let st = status_module(&self.id).unwrap_or_default();
        let mut v = serde_json::to_value(&st).unwrap_or_else(|_| json!({}));
        let current = st.index.and_then(|i| st.items.get(i)).map(|i| i.name.clone());
        v["playback"] = v["state"].clone();
        v["state"] = json!(if st.state == "error" { "error" } else { "running" });
        v["last_error"] = json!(st.error);
        v["video_format"] = json!(self.fmt.describe());
        v["audio_channels"] = json!(2);
        v["current"] = json!(current);
        v
    }
}

/// GStreamer description for `path` → the sender's format. `sync`: the sinks
/// keep to the pipeline clock (the bus); else the consumer paces them.
fn describe(path: &str, fmt: &VideoFormat, sync: bool) -> String {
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
            ! videoconvert ! {caps} ! appsink name=vsink sync={sync} async=false max-buffers=2 \
         d. ! queue max-size-time=2000000000 max-size-buffers=0 max-size-bytes=0 \
            ! audioconvert ! audioresample \
            ! audio/x-raw,format=S32LE,rate=48000,channels=2,layout=interleaved \
            ! appsink name=asink sync={sync} async=false max-buffers=16",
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

fn launch(owner: &Owner, item: &Item, fmt: &VideoFormat, out: &Out) -> Result<Playing> {
    let desc = describe(&item.path.to_string_lossy(), fmt, matches!(out, Out::Bus(_)));
    let pipeline = gst::parse::launch(&desc)
        .with_context(|| format!("playback {owner}: {desc}"))?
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
        let (out, fl, fmt) = (out.clone(), flushing.clone(), fmt.clone());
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
                    let frame = Arc::new(map[..need].to_vec()) as FrameRef;
                    match &out {
                        Out::Queue(q, _) => {
                            // Paced by the transmit thread taking frames.
                            while q.len() >= 2 {
                                if fl.load(Ordering::Relaxed) {
                                    return Err(gst::FlowError::Flushing);
                                }
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            q.push(frame);
                        }
                        Out::Bus(s) => crate::tap::publish_video(s, &fmt, frame),
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }
    {
        let (fl, out, owner) = (flushing.clone(), out.clone(), owner.clone());
        let mut logged = false;
        asink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let Some(buf) = sample.buffer() else { return Ok(gst::FlowSuccess::Ok) };
                    let Ok(map) = buf.map_readable() else { return Ok(gst::FlowSuccess::Ok) };
                    let sender = match &out {
                        Out::Bus(s) => {
                            crate::tap::publish_audio(s, &stereo_to_8ch(&map));
                            return Ok(gst::FlowSuccess::Ok);
                        }
                        Out::Queue(_, n) => *n,
                    };
                    let ring = AUDIO.lock().get(&sender).cloned();
                    if !logged {
                        logged = true;
                        tracing::info!(%owner, bytes = map.len(), attached = ring.is_some(), "ST 2110 playback: first audio buffer");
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
    owner: Owner,
    fmt: VideoFormat,
    out: Out,
    rx: Receiver<Cmd>,
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
) {
    let mut playing: Option<Playing> = None;
    let mut want: Option<Wanted> = None;
    let mut error: Option<String> = None;
    let set_wanted = |w: &Option<Wanted>| match w {
        Some(w) => {
            WANTED.lock().insert(owner.clone(), w.clone());
        }
        None => {
            WANTED.lock().remove(&owner);
        }
    };
    // Start item `w.index` (skipping files that fail); None when nothing can play.
    let start = |w: &mut Wanted, error: &mut Option<String>| -> Option<Playing> {
        for _ in 0..w.items.len() {
            let item = w.items[w.index].clone();
            match launch(&owner, &item, &fmt, &out) {
                Ok(p) => {
                    if w.paused {
                        let _ = p.pipeline.set_state(gst::State::Paused);
                    }
                    *error = None;
                    tracing::info!(%owner, file = %item.name, "playback: playing");
                    return Some(p);
                }
                Err(e) => {
                    tracing::warn!(%owner, file = %item.name, error = %format!("{e:#}"), "playback: can't play");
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
                    out.black(&fmt);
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
                out.black(&fmt);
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
                            tracing::warn!(%owner, error = %e.error(), debug = ?e.debug(), "playback error");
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
                    tracing::info!(%owner, "playback: end of list");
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
        let d = describe("/media/a b.mp4", &fmt, false);
        assert!(d.contains("vsink sync=false") && describe("x", &fmt, true).contains("vsink sync=true"));
        assert!(d.contains("framerate=50/1 ! interlace"), "{d}");
        assert!(d.contains("location=\"/media/a b.mp4\""));
        let p = crate::format::parse_fmtp(
            "sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=50; depth=10",
        )
        .unwrap();
        assert!(!describe("x", &p, false).contains("interlace top"));
    }
}
