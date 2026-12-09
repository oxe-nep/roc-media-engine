//! Mezz recorder for ST 2110 inputs: DNxHD (MXF) or ProRes (MOV) with 16
//! mono 24-bit PCM tracks and time-of-day timecode, straight from the
//! receive path.
//!
//! The receive workers offer every assembled frame (by reference) and every
//! 16-channel audio chunk with its RTP time. Senders and this host are
//! locked to the same PTP, so RTP time gives each frame its absolute frame
//! number (TAI × frame rate) and each sample its absolute sample number. The
//! recording is built on that timeline:
//!
//! - it starts on a chosen frame: ganged ISO recordings pass the same start
//!   time, so they begin on the same frame with the same timecode,
//! - a missing frame repeats the previous one and missing audio is silence,
//!   so picture and sound stay in sync and end with the same length,
//! - the timecode is the first frame's PTP time of day (local time).
//!
//! Encoding and muxing run in an `ffmpeg` process: planar video on stdin,
//! 16-channel S32LE audio on fd 3. If the engine dies, ffmpeg sees the end of
//! its input and still closes the file properly.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::{Condvar, Mutex};
use serde::Serialize;

use crate::audio::MON_CHANNELS;
use crate::format::VideoFormat;
use crate::tx::FrameRef;

/// Audio tracks in every recording (mono each); channels the input does not
/// carry are silent.
pub const TRACKS: usize = MON_CHANNELS;
const AUDIO_RATE: u128 = 48_000;
const NS: u128 = 1_000_000_000;
/// TAI - UTC, seconds (unchanged since 2017).
const TAI_UTC_S: i128 = 37;
/// Frames handed over but not yet taken by the recorder thread (each holds
/// a receive buffer). More means the recorder is far behind: drop.
const MAX_VIDEO_INFLIGHT: usize = 8;
/// Messages queued for the recorder thread (audio is 200 chunks/s).
const QUEUE: usize = 2048;
/// Frames waiting for the video writer.
const VIDEO_PIPE_FRAMES: usize = 4;
/// Frames the recorder thread holds while the writer is busy. It never
/// blocks on video (audio would stop flowing); beyond this a frame becomes
/// a repeat of the previous one (the timeline stays exact).
const VIDEO_BACKLOG: usize = 8;
/// Audio chunks kept from before the first frame (the first frame's audio
/// arrives before the frame is assembled).
const PREROLL_CHUNKS: usize = 400;
/// No audio this long behind the picture: write silence (the input has no
/// audio, or lost it).
const AUDIO_STALL_NS: u128 = 500_000_000;
/// After a stop request, wait this long for the last frame / samples.
const STOP_GRACE: Duration = Duration::from_millis(1500);
/// A gap longer than this is not filled with repeats (the input was gone);
/// the recording continues after it.
const MAX_FILL_S: u128 = 10;

/// Encoder and container, resolved from the record preset.
#[derive(Clone, Debug)]
pub struct Encoding {
    /// ffmpeg output video options (`-c:v dnxhd -b:v 185M`, ...).
    pub video_args: Vec<String>,
    /// Feed 10-bit (`yuv422p10le`) instead of 8-bit (`yuv422p`).
    pub ten_bit: bool,
    pub container: Container,
    /// For logs / status (`DNxHD 185x`, `ProRes 422 HQ`).
    pub label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Container {
    Mxf,
    Mov,
}

impl Container {
    fn ffmpeg_format(self) -> &'static str {
        match self {
            Container::Mxf => "mxf",
            Container::Mov => "mov",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Spec {
    pub device: u32,
    pub channel_id: u32,
    pub path: String,
    pub encoding: Encoding,
    /// First frame at or after this TAI time (ns); `None` = next frame.
    pub start_at_tai_ns: Option<u128>,
}

/// Live counters (status, logs).
#[derive(Clone, Debug, Default, Serialize)]
pub struct Stats {
    pub state: &'static str,
    pub label: String,
    pub path: String,
    /// Timecode of the first frame.
    pub start_tc: Option<String>,
    /// TAI time of the first frame, ns.
    pub start_tai_ns: Option<u128>,
    pub frames: u64,
    /// Frames that never arrived and were filled with the previous one.
    pub repeated: u64,
    /// Frames that arrived twice / too late for their slot.
    pub late: u64,
    /// Frames dropped because the recorder (encoder) could not keep up.
    pub overload: u64,
    /// Samples of silence written for missing audio.
    pub audio_filled: u64,
    pub audio_late: u64,
    /// RTP time not usable (source not PTP-locked): counted sequentially.
    pub unaligned: u64,
    pub error: Option<String>,
    pub ffmpeg: Option<String>,
}

enum Msg {
    Video { fmt: Arc<VideoFormat>, ts: u32, tai: u128, frame: FrameRef },
    Audio { ts: u32, tai: u128, pcm: Vec<i32> },
    Stop(Option<u128>),
}

struct Ctl {
    device: u32,
    tx: SyncSender<Msg>,
    inflight: AtomicUsize,
    stats: Mutex<Stats>,
    done: Mutex<Option<Result<(), String>>>,
    done_cv: Condvar,
    stop_sent: AtomicBool,
}

static RECS: LazyLock<Mutex<HashMap<u32, Vec<Arc<Ctl>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static ANY: AtomicBool = AtomicBool::new(false);
/// Last format seen per device (so the receive worker does not clone it per frame).
static FMTS: LazyLock<Mutex<HashMap<u32, Arc<VideoFormat>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn tai_now() -> u128 {
    crate::clock::tai_now_ns().unwrap_or(0)
}

/// Is `device` being recorded? (Checked per frame on the receive worker.)
pub fn wants(device: u32) -> bool {
    ANY.load(Ordering::Relaxed) && RECS.lock().contains_key(&device)
}

/// From a receive worker: an assembled frame of `device` and its RTP time.
pub fn offer_video(device: u32, fmt: &VideoFormat, rtp_ts: u32, frame: &FrameRef) {
    if !ANY.load(Ordering::Relaxed) {
        return;
    }
    let recs = RECS.lock();
    let Some(list) = recs.get(&device) else { return };
    let fmt = {
        let mut f = FMTS.lock();
        match f.get(&device) {
            Some(a) if a.as_ref() == fmt => a.clone(),
            _ => {
                let a = Arc::new(fmt.clone());
                f.insert(device, a.clone());
                a
            }
        }
    };
    let tai = tai_now();
    for c in list {
        if c.inflight.load(Ordering::Relaxed) >= MAX_VIDEO_INFLIGHT {
            c.stats.lock().overload += 1;
            continue;
        }
        let m = Msg::Video { fmt: fmt.clone(), ts: rtp_ts, tai, frame: frame.clone() };
        match c.tx.try_send(m) {
            Ok(()) => {
                c.inflight.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) => c.stats.lock().overload += 1,
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// From a receive worker: one audio chunk of `device` (`MON_CHANNELS`
/// interleaved, S32 left-justified 24-bit) and its RTP time.
pub fn offer_audio(device: u32, rtp_ts: u32, full: &[i32]) {
    if !ANY.load(Ordering::Relaxed) {
        return;
    }
    let recs = RECS.lock();
    let Some(list) = recs.get(&device) else { return };
    let tai = tai_now();
    for c in list {
        let _ = c.tx.try_send(Msg::Audio { ts: rtp_ts, tai, pcm: full.to_vec() });
    }
}

/// Status of every running recording, by device.
pub fn status_json() -> serde_json::Value {
    let recs = RECS.lock();
    let mut v = Vec::new();
    for (d, list) in recs.iter() {
        for c in list {
            let mut s = serde_json::to_value(&*c.stats.lock()).unwrap_or_default();
            if let Some(o) = s.as_object_mut() {
                o.insert("device".into(), (*d).into());
            }
            v.push(s);
        }
    }
    serde_json::Value::Array(v)
}

/// A running recording. Dropping it does not stop it: call `stop`.
pub struct Recording {
    ctl: Arc<Ctl>,
}

impl Recording {
    pub fn stop(&self, at_tai_ns: Option<u128>) {
        if !self.ctl.stop_sent.swap(true, Ordering::SeqCst) {
            // Blocking send: the stop must not be lost in a full queue.
            let _ = self.ctl.tx.send(Msg::Stop(at_tai_ns));
        }
    }

    /// Wait until the file is closed.
    pub fn wait(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut done = self.ctl.done.lock();
        while done.is_none() {
            if self.ctl.done_cv.wait_until(&mut done, deadline).timed_out() {
                bail!("recording on input {} did not finish in {:?}", self.ctl.device, timeout);
            }
        }
        done.clone().unwrap_or(Ok(())).map_err(|e| anyhow!(e))
    }

    pub fn stats(&self) -> Stats {
        self.ctl.stats.lock().clone()
    }
}

/// Start recording `spec.device`.
pub fn start(spec: Spec) -> Result<Recording> {
    if !cfg!(unix) {
        bail!("mezz recording needs Linux");
    }
    let (tx, rx) = sync_channel(QUEUE);
    let ctl = Arc::new(Ctl {
        device: spec.device,
        tx,
        inflight: AtomicUsize::new(0),
        stats: Mutex::new(Stats {
            state: "waiting",
            label: spec.encoding.label.clone(),
            path: spec.path.clone(),
            ..Default::default()
        }),
        done: Mutex::new(None),
        done_cv: Condvar::new(),
        stop_sent: AtomicBool::new(false),
    });
    {
        let mut recs = RECS.lock();
        recs.entry(spec.device).or_default().push(ctl.clone());
        ANY.store(true, Ordering::Relaxed);
    }
    let c = ctl.clone();
    let name = format!("rec-{}", spec.device);
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            let device = spec.device;
            let result = Recorder::new(spec, c.clone(), rx).run();
            if let Err(e) = &result {
                tracing::error!(device, error = %e, "mezz recording failed");
                c.stats.lock().error.get_or_insert_with(|| e.to_string());
            }
            {
                let mut recs = RECS.lock();
                if let Some(list) = recs.get_mut(&device) {
                    list.retain(|x| !Arc::ptr_eq(x, &c));
                    if list.is_empty() {
                        recs.remove(&device);
                    }
                }
                ANY.store(!recs.is_empty(), Ordering::Relaxed);
            }
            let mut st = c.stats.lock();
            st.state = if result.is_ok() { "done" } else { "failed" };
            drop(st);
            *c.done.lock() = Some(result.map_err(|e| e.to_string()));
            c.done_cv.notify_all();
        })
        .context("spawn recorder thread")?;
    Ok(Recording { ctl })
}

// ---------------------------------------------------------------- timeline

/// Frame rate as an exact fraction (frames, not fields).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rate {
    num: u128,
    den: u128,
}

impl Rate {
    fn of(fmt: &VideoFormat) -> Self {
        Rate { num: fmt.rate_num.max(1) as u128, den: fmt.rate_den.max(1) as u128 }
    }

    /// Frame containing TAI time `t` ns, rounded to the nearest frame start.
    fn frame_near(self, t: u128) -> u128 {
        (t * self.num * 2 + self.den * NS) / (2 * self.den * NS)
    }

    /// First frame starting at or after `t`.
    fn frame_at_or_after(self, t: u128) -> u128 {
        (t * self.num).div_ceil(self.den * NS)
    }

    /// Start of frame `n`, TAI ns.
    fn frame_time(self, n: u128) -> u128 {
        n * self.den * NS / self.num
    }

    /// First audio sample of frame `n` (absolute 48 kHz sample number).
    fn sample_of(self, n: u128) -> u128 {
        (n * AUDIO_RATE * self.den).div_ceil(self.num)
    }

    fn per_second(self) -> u128 {
        self.num.div_ceil(self.den)
    }
}

/// Absolute media-clock count of RTP time `ts`, given TAI now; `None` when
/// the RTP time is implausible (source not PTP-locked).
fn unwrap_ts(ts: u32, rate: u128, tai: u128) -> Option<u128> {
    let now = tai * rate / NS;
    let ago = (now as u32).wrapping_sub(ts) as i32 as i128;
    let age_ns = ago * NS as i128 / rate as i128;
    if !(-50_000_000..=2_000_000_000).contains(&age_ns) {
        return None;
    }
    Some((now as i128 - ago) as u128)
}

/// Time-of-day timecode (local time) of frame `n`. Integer rates count
/// frames within the second; 29.97 / 59.94 use drop-frame (`;`).
pub fn timecode(n: u128, num: u32, den: u32, utc_offset_s: i64) -> String {
    let rate = Rate { num: num.max(1) as u128, den: den.max(1) as u128 };
    let tai_ns = rate.frame_time(n) as i128;
    let local_ns = tai_ns - TAI_UTC_S * NS as i128 + utc_offset_s as i128 * NS as i128;
    let day = 86_400 * NS as i128;
    let tod = local_ns.rem_euclid(day) as u128;
    if rate.num % rate.den == 0 {
        let fps = rate.num / rate.den;
        let s = tod / NS;
        // TAI and local seconds share boundaries (whole-second offsets).
        let ff = n % fps;
        return format!("{:02}:{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60, ff);
    }
    let nominal = rate.per_second();
    let mut f = tod * rate.num / (rate.den * NS);
    let sep = if nominal == 30 || nominal == 60 {
        // SMPTE drop-frame: skip frame numbers 0,1 (0-3 at 60) each minute
        // except every tenth.
        let drop = nominal / 15;
        let per_10min = nominal * 600 - drop * 9;
        let per_min = nominal * 60 - drop;
        let d = f / per_10min;
        let m = f % per_10min;
        f += drop * 9 * d + if m > drop { drop * ((m - drop) / per_min) } else { 0 };
        ';'
    } else {
        ':'
    };
    let ff = f % nominal;
    let s = f / nominal;
    format!("{:02}:{:02}:{:02}{sep}{:02}", s / 3600 % 24, s / 60 % 60, s % 60, ff)
}

fn utc_offset_at(tai_ns: u128) -> i64 {
    use chrono::{Local, Offset, TimeZone};
    let utc_s = (tai_ns / NS) as i64 - TAI_UTC_S as i64;
    Local
        .timestamp_opt(utc_s, 0)
        .single()
        .map(|t| t.offset().fix().local_minus_utc() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------- recorder

enum VMsg {
    Frame(FrameRef),
    Repeat(u64),
}

struct Running {
    fmt: Arc<VideoFormat>,
    rate: Rate,
    child: Child,
    vtx: Option<SyncSender<VMsg>>,
    /// Video the writer has not taken yet.
    backlog: VecDeque<VMsg>,
    atx: Option<SyncSender<Vec<u8>>>,
    writers: Vec<std::thread::JoinHandle<()>>,
    /// Next frame / sample to write (absolute numbers).
    n_next: u128,
    s_next: u128,
    /// Last frame number seen (sequential fallback when unaligned).
    n_last: u128,
    /// Ever wrote a frame (a repeat needs one).
    have_frame: bool,
}

struct Recorder {
    spec: Spec,
    ctl: Arc<Ctl>,
    rx: Receiver<Msg>,
    preroll: VecDeque<(u128, Vec<i32>)>,
    run: Option<Running>,
    /// Stop: last frame (exclusive) and when the stop was asked.
    end: Option<(u128, Instant)>,
    stop_requested: Option<(Option<u128>, Instant)>,
}

impl Recorder {
    fn new(spec: Spec, ctl: Arc<Ctl>, rx: Receiver<Msg>) -> Self {
        Recorder { spec, ctl, rx, preroll: VecDeque::new(), run: None, end: None, stop_requested: None }
    }

    fn run(mut self) -> Result<()> {
        let device = self.spec.device;
        tracing::info!(device, path = %self.spec.path, enc = %self.spec.encoding.label, "mezz recording armed");
        loop {
            let busy = self.run.as_ref().is_some_and(|r| !r.backlog.is_empty());
            let wait = if busy { Duration::from_millis(2) } else { Duration::from_millis(100) };
            match self.rx.recv_timeout(wait) {
                Ok(Msg::Video { fmt, ts, tai, frame }) => {
                    self.ctl.inflight.fetch_sub(1, Ordering::Relaxed);
                    self.video(fmt, ts, tai, frame)?;
                }
                Ok(Msg::Audio { ts, tai, pcm }) => self.audio(ts, tai, pcm)?,
                Ok(Msg::Stop(at)) => self.request_stop(at),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => self.request_stop(None),
            }
            if let Some(r) = self.run.as_mut() {
                flush_video(r, false)?;
            }
            if self.finished()? {
                return self.close();
            }
        }
    }

    fn request_stop(&mut self, at: Option<u128>) {
        if self.stop_requested.is_some() {
            return;
        }
        self.stop_requested = Some((at, Instant::now()));
        if let Some(r) = &self.run {
            let n_end = match at {
                Some(t) => r.rate.frame_at_or_after(t).max(r.n_next),
                None => r.n_next,
            };
            self.end = Some((n_end, Instant::now()));
            tracing::info!(device = self.spec.device, frames_to_go = (n_end - r.n_next) as u64, "mezz recording stopping");
        }
    }

    /// Done once picture and sound reached the end (or the grace ran out:
    /// then pad).
    fn finished(&mut self) -> Result<bool> {
        let Some((at, asked)) = self.stop_requested else { return Ok(false) };
        let Some(r) = self.run.as_mut() else {
            // Never started (no picture): nothing to close.
            let _ = at;
            return Ok(true);
        };
        let (n_end, _) = self.end.unwrap_or((r.n_next, asked));
        let s_end = r.rate.sample_of(n_end);
        if r.n_next >= n_end && r.s_next >= s_end {
            return Ok(true);
        }
        if asked.elapsed() < STOP_GRACE {
            return Ok(false);
        }
        // Pad the missing tail.
        if r.n_next < n_end && r.have_frame {
            let k = (n_end - r.n_next) as u64;
            queue_video(r, VMsg::Repeat(k))?;
            self.ctl.stats.lock().repeated += k;
            r.n_next = n_end;
        }
        if r.s_next < s_end {
            let k = s_end - r.s_next;
            write_silence(r, k)?;
            self.ctl.stats.lock().audio_filled += k as u64;
        }
        Ok(true)
    }

    fn video(&mut self, fmt: Arc<VideoFormat>, ts: u32, tai: u128, frame: FrameRef) -> Result<()> {
        if self.run.is_none() {
            if self.stop_requested.is_some() {
                return Ok(());
            }
            let rate = Rate::of(&fmt);
            let n = match unwrap_ts(ts, 90_000, tai) {
                Some(t) => rate.frame_near(t * NS / 90_000),
                None => {
                    self.ctl.stats.lock().unaligned += 1;
                    rate.frame_near(tai)
                }
            };
            let n0 = match self.spec.start_at_tai_ns {
                Some(t) => {
                    let n_start = rate.frame_at_or_after(t);
                    if n < n_start {
                        return Ok(());
                    }
                    n_start
                }
                None => n,
            };
            self.begin(fmt.clone(), n0)?;
        }
        let r = self.run.as_mut().expect("running");
        if fmt.as_ref() != r.fmt.as_ref() {
            let e = format!("input format changed to {} — recording ended", fmt.describe());
            tracing::warn!(device = self.spec.device, "{e}");
            self.ctl.stats.lock().error = Some(e);
            self.request_stop(None);
            return Ok(());
        }
        let n = match unwrap_ts(ts, 90_000, tai) {
            Some(t) => r.rate.frame_near(t * NS / 90_000),
            None => {
                self.ctl.stats.lock().unaligned += 1;
                r.n_last + 1
            }
        };
        r.n_last = n;
        let n_end = self.end.map(|e| e.0);
        if n < r.n_next {
            self.ctl.stats.lock().late += 1;
            return Ok(());
        }
        if n_end.is_some_and(|e| n >= e) {
            return Ok(());
        }
        if n > r.n_next && r.have_frame {
            let gap = n - r.n_next;
            if gap <= MAX_FILL_S * r.rate.per_second() {
                queue_video(r, VMsg::Repeat(gap as u64))?;
                self.ctl.stats.lock().repeated += gap as u64;
            } else {
                // The input was gone for long: continue the file after the gap
                // (audio skips the same span, so they stay in sync).
                tracing::warn!(device = self.spec.device, gap_frames = gap as u64, "long input gap — not filled");
                r.s_next = r.s_next.max(r.rate.sample_of(n));
            }
        }
        r.n_next = n;
        if r.backlog.len() >= VIDEO_BACKLOG && r.have_frame {
            // Writer far behind: this slot repeats the previous frame.
            drop(frame);
            queue_video(r, VMsg::Repeat(1))?;
            self.ctl.stats.lock().overload += 1;
        } else {
            queue_video(r, VMsg::Frame(frame))?;
            r.have_frame = true;
            self.ctl.stats.lock().frames += 1;
        }
        r.n_next += 1;
        // Audio that stopped arriving: silence up to a little behind the picture.
        let s_video = r.rate.sample_of(r.n_next);
        let lag = AUDIO_STALL_NS * AUDIO_RATE / NS;
        if r.s_next + lag < s_video {
            let k = s_video - lag / 2 - r.s_next;
            write_silence(r, k)?;
            self.ctl.stats.lock().audio_filled += k as u64;
        }
        Ok(())
    }

    fn audio(&mut self, ts: u32, tai: u128, pcm: Vec<i32>) -> Result<()> {
        let s = match unwrap_ts(ts, AUDIO_RATE, tai) {
            Some(s) => s,
            None => {
                self.ctl.stats.lock().unaligned += 1;
                match &self.run {
                    Some(r) => r.s_next,
                    None => return Ok(()),
                }
            }
        };
        let Some(r) = self.run.as_mut() else {
            self.preroll.push_back((s, pcm));
            while self.preroll.len() > PREROLL_CHUNKS {
                self.preroll.pop_front();
            }
            return Ok(());
        };
        let s_end = self.end.map(|e| r.rate.sample_of(e.0));
        write_audio(r, &self.ctl, s, &pcm, s_end)
    }

    fn begin(&mut self, fmt: Arc<VideoFormat>, n0: u128) -> Result<()> {
        let rate = Rate::of(&fmt);
        let t0 = rate.frame_time(n0);
        let tc = timecode(n0, fmt.rate_num, fmt.rate_den, utc_offset_at(t0));
        let enc = &self.spec.encoding;
        let args = ffmpeg_args(&fmt, enc, &tc, &self.spec.path);
        tracing::info!(
            device = self.spec.device,
            channel = self.spec.channel_id,
            format = %fmt.describe(),
            enc = %enc.label,
            timecode = %tc,
            path = %self.spec.path,
            "mezz recording started"
        );
        let (mut child, stdin, audio_pipe) = spawn_ffmpeg(&args)?;
        if let Some(err) = child.stderr.take() {
            let ctl = self.ctl.clone();
            let device = self.spec.device;
            std::thread::Builder::new()
                .name(format!("rec-{device}-log"))
                .spawn(move || {
                    for line in BufReader::new(err).lines().map_while(|l| l.ok()) {
                        tracing::warn!(device, "ffmpeg: {line}");
                        ctl.stats.lock().ffmpeg = Some(line);
                    }
                })
                .ok();
        }
        let (vtx, vrx) = sync_channel::<VMsg>(VIDEO_PIPE_FRAMES);
        let (atx, arx) = sync_channel::<Vec<u8>>(PREROLL_CHUNKS * 2);
        let mut writers = Vec::new();
        {
            let fmt = fmt.clone();
            let ten = enc.ten_bit;
            let ctl = self.ctl.clone();
            writers.push(
                std::thread::Builder::new()
                    .name(format!("rec-{}-v", self.spec.device))
                    .spawn(move || video_writer(&fmt, ten, vrx, stdin, &ctl))
                    .context("spawn video writer")?,
            );
        }
        {
            let ctl = self.ctl.clone();
            writers.push(
                std::thread::Builder::new()
                    .name(format!("rec-{}-a", self.spec.device))
                    .spawn(move || audio_writer(arx, audio_pipe, &ctl))
                    .context("spawn audio writer")?,
            );
        }
        {
            let mut st = self.ctl.stats.lock();
            st.state = "recording";
            st.start_tc = Some(tc);
            st.start_tai_ns = Some(t0);
        }
        let s0 = rate.sample_of(n0);
        self.run = Some(Running {
            fmt,
            rate,
            child,
            vtx: Some(vtx),
            backlog: VecDeque::new(),
            atx: Some(atx),
            writers,
            n_next: n0,
            s_next: s0,
            n_last: n0.saturating_sub(1),
            have_frame: false,
        });
        // A stop that came before the first frame.
        if let Some((at, _)) = self.stop_requested.take() {
            self.request_stop(at);
        }
        // Audio that arrived before the picture.
        let pre: Vec<_> = self.preroll.drain(..).collect();
        let r = self.run.as_mut().expect("running");
        for (s, pcm) in pre {
            write_audio(r, &self.ctl, s, &pcm, None)?;
        }
        Ok(())
    }

    /// Close the pipes, let ffmpeg finish the file.
    fn close(mut self) -> Result<()> {
        let Some(mut r) = self.run.take() else {
            bail!("no picture on input {} — nothing recorded", self.spec.device);
        };
        self.ctl.stats.lock().state = "closing";
        flush_video(&mut r, true)?;
        r.vtx = None;
        r.atx = None;
        for w in r.writers.drain(..) {
            let _ = w.join();
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(s) = r.child.try_wait()? {
                break s;
            }
            if Instant::now() > deadline {
                let _ = r.child.kill();
                bail!("ffmpeg did not finish {} — killed", self.spec.path);
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let st = self.ctl.stats.lock().clone();
        tracing::info!(
            device = self.spec.device,
            path = %self.spec.path,
            frames = st.frames + st.repeated,
            repeated = st.repeated,
            late = st.late,
            overload = st.overload,
            audio_filled = st.audio_filled,
            timecode = ?st.start_tc,
            "mezz recording closed"
        );
        if !status.success() {
            bail!("ffmpeg exited with {status} ({})", st.ffmpeg.unwrap_or_default());
        }
        if let Some(e) = self.ctl.stats.lock().error.clone() {
            if st.frames == 0 {
                bail!(e);
            }
        }
        Ok(())
    }
}

/// Queue video for the writer (never blocks).
fn queue_video(r: &mut Running, m: VMsg) -> Result<()> {
    // Consecutive repeats merge.
    if let (VMsg::Repeat(k), Some(VMsg::Repeat(prev))) = (&m, r.backlog.back_mut()) {
        *prev += *k;
        return Ok(());
    }
    r.backlog.push_back(m);
    flush_video(r, false)
}

/// Hand backlog to the writer; `block` = wait until all is taken (closing).
fn flush_video(r: &mut Running, block: bool) -> Result<()> {
    let tx = r.vtx.as_ref().ok_or_else(|| anyhow!("video pipe closed"))?;
    while let Some(m) = r.backlog.pop_front() {
        if block {
            tx.send(m).map_err(|_| anyhow!("ffmpeg stopped taking video"))?;
            continue;
        }
        match tx.try_send(m) {
            Ok(()) => {}
            Err(TrySendError::Full(m)) => {
                r.backlog.push_front(m);
                break;
            }
            Err(TrySendError::Disconnected(_)) => bail!("ffmpeg stopped taking video"),
        }
    }
    Ok(())
}

fn send_audio(r: &mut Running, bytes: Vec<u8>) -> Result<()> {
    let tx = r.atx.as_ref().ok_or_else(|| anyhow!("audio pipe closed"))?;
    tx.send(bytes).map_err(|_| anyhow!("ffmpeg stopped taking audio"))
}

fn write_silence(r: &mut Running, samples: u128) -> Result<()> {
    let mut left = samples as usize;
    while left > 0 {
        let k = left.min(4800);
        send_audio(r, vec![0u8; k * TRACKS * 4])?;
        left -= k;
    }
    r.s_next += samples;
    Ok(())
}

/// Write the part of chunk `pcm` (starting at absolute sample `s`) that
/// the file still needs; fill a gap before it with silence.
fn write_audio(r: &mut Running, ctl: &Ctl, s: u128, pcm: &[i32], s_end: Option<u128>) -> Result<()> {
    let len = (pcm.len() / TRACKS) as u128;
    let mut s = s;
    let mut pcm = pcm;
    if s + len <= r.s_next {
        ctl.stats.lock().audio_late += 1;
        return Ok(());
    }
    if s < r.s_next {
        let skip = (r.s_next - s) as usize;
        pcm = &pcm[skip * TRACKS..];
        s = r.s_next;
    }
    if s > r.s_next {
        let gap = s - r.s_next;
        if gap > MAX_FILL_S * AUDIO_RATE {
            // Long outage: the picture skipped it too (see `video`).
            r.s_next = s;
        } else {
            write_silence(r, gap)?;
            ctl.stats.lock().audio_filled += gap as u64;
        }
    }
    let mut n = pcm.len() / TRACKS;
    if let Some(e) = s_end {
        n = n.min(e.saturating_sub(r.s_next) as usize);
    }
    if n == 0 {
        return Ok(());
    }
    let mut bytes = Vec::with_capacity(n * TRACKS * 4);
    for v in &pcm[..n * TRACKS] {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    send_audio(r, bytes)?;
    r.s_next += n as u128;
    Ok(())
}

// ---------------------------------------------------------------- ffmpeg

fn ffmpeg_args(fmt: &VideoFormat, enc: &Encoding, tc: &str, path: &str) -> Vec<String> {
    let pix = if enc.ten_bit { "yuv422p10le" } else { "yuv422p" };
    let mut a: Vec<String> = [
        "-nostdin", "-hide_banner", "-nostats", "-loglevel", "warning",
        // Raw inputs with explicit parameters: no probing. (Probing one
        // input blocks reading the other while it opens.)
        "-probesize", "32", "-analyzeduration", "0",
        "-thread_queue_size", "64", "-f", "rawvideo", "-pix_fmt", pix,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.extend([
        "-s".into(),
        format!("{}x{}", fmt.width, fmt.height),
        "-framerate".into(),
        format!("{}/{}", fmt.rate_num, fmt.rate_den),
        "-i".into(),
        "pipe:0".into(),
    ]);
    a.extend(
        ["-probesize", "32", "-analyzeduration", "0", "-thread_queue_size", "4096", "-f", "s32le", "-ar", "48000", "-ch_layout", "hexadecagonal", "-i", "pipe:3"]
            .iter()
            .map(|s| s.to_string()),
    );
    let labels: String = (0..TRACKS).map(|i| format!("[a{i}]")).collect();
    a.extend(["-filter_complex".into(), format!("[1:a]channelsplit=channel_layout=hexadecagonal{labels}")]);
    a.extend(["-map".into(), "0:v".into()]);
    if fmt.interlaced {
        a.extend(["-vf".into(), "setfield=tff".into()]);
    }
    a.extend(enc.video_args.iter().cloned());
    if fmt.interlaced {
        a.extend(["-flags".into(), "+ildct+ilme".into(), "-field_order".into(), "tt".into()]);
    } else {
        a.extend(["-field_order".into(), "progressive".into()]);
    }
    let (prim, trc, mat) = match fmt.colorimetry.as_str() {
        "BT2020" | "BT2100" => ("bt2020", "bt709", "bt2020nc"),
        "BT601" => ("smpte170m", "smpte170m", "smpte170m"),
        _ => ("bt709", "bt709", "bt709"),
    };
    a.extend([
        "-color_primaries".into(), prim.into(),
        "-color_trc".into(), trc.into(),
        "-colorspace".into(), mat.into(),
        "-color_range".into(), "tv".into(),
    ]);
    for i in 0..TRACKS {
        a.extend(["-map".into(), format!("[a{i}]")]);
    }
    a.extend(["-c:a".into(), "pcm_s24le".into(), "-timecode".into(), tc.into()]);
    a.extend(["-f".into(), enc.container.ffmpeg_format().into(), "-y".into(), path.into()]);
    a
}

#[cfg(unix)]
fn spawn_ffmpeg(args: &[String]) -> Result<(Child, ChildStdin, std::fs::File)> {
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;

    let mut fds = [0i32; 2];
    // SAFETY: plain pipe creation into a local array.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        bail!("pipe: {}", std::io::Error::last_os_error());
    }
    let (r, w) = (fds[0], fds[1]);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            // The audio pipe becomes fd 3 (`pipe:3`), without close-on-exec.
            let ok = if r == 3 { libc::fcntl(3, libc::F_SETFD, 0) } else { libc::dup2(r, 3) };
            if ok < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Nothing else of the engine's (DPDK memfds, sockets) goes along.
            libc::syscall(libc::SYS_close_range, 4u32, u32::MAX, 0u32);
            Ok(())
        });
    }
    let spawned = cmd.spawn();
    // SAFETY: our copy of the read end; the child has its own.
    unsafe { libc::close(r) };
    // SAFETY: we own `w` from here on.
    let audio = unsafe { std::fs::File::from_raw_fd(w) };
    let mut child = spawned.context("start ffmpeg")?;
    let stdin = child.stdin.take().ok_or_else(|| anyhow!("ffmpeg stdin"))?;
    // Bigger pipes: fewer wake-ups for 5–8 MB frames.
    // SAFETY: fcntl on fds we own.
    unsafe {
        libc::fcntl(stdin.as_raw_fd(), libc::F_SETPIPE_SZ, 1 << 20);
        libc::fcntl(audio.as_raw_fd(), libc::F_SETPIPE_SZ, 1 << 20);
    }
    Ok((child, stdin, audio))
}

#[cfg(not(unix))]
fn spawn_ffmpeg(_args: &[String]) -> Result<(Child, ChildStdin, std::fs::File)> {
    bail!("mezz recording needs Linux")
}

fn video_writer(fmt: &VideoFormat, ten_bit: bool, rx: Receiver<VMsg>, mut out: ChildStdin, ctl: &Ctl) {
    let mut buf = Vec::new();
    for m in rx {
        let res = match m {
            VMsg::Frame(f) => {
                unpack_planar(fmt, (*f).as_ref(), ten_bit, &mut buf);
                drop(f);
                out.write_all(&buf)
            }
            VMsg::Repeat(k) => (0..k).try_for_each(|_| out.write_all(&buf)),
        };
        if let Err(e) = res {
            ctl.stats.lock().error.get_or_insert_with(|| format!("writing video to ffmpeg: {e}"));
            return;
        }
    }
}

fn audio_writer(rx: Receiver<Vec<u8>>, mut out: std::fs::File, ctl: &Ctl) {
    for b in rx {
        if let Err(e) = out.write_all(&b) {
            ctl.stats.lock().error.get_or_insert_with(|| format!("writing audio to ffmpeg: {e}"));
            return;
        }
    }
}

/// 2110-20 pgroups (4:2:2, 8 or 10 bit) → planar Y, Cb, Cr: 16-bit LE
/// (10-bit values) or 8-bit.
pub fn unpack_planar(fmt: &VideoFormat, src: &[u8], ten_bit: bool, out: &mut Vec<u8>) {
    let w = fmt.width as usize;
    let h = fmt.height as usize;
    let cw = w / 2;
    let bps = if ten_bit { 2 } else { 1 };
    let (y_len, c_len) = (w * h * bps, cw * h * bps);
    out.resize(y_len + 2 * c_len, 0);
    let (y_plane, rest) = out.split_at_mut(y_len);
    let (cb_plane, cr_plane) = rest.split_at_mut(c_len);
    let (pg, _) = fmt.pgroup();
    let stride = fmt.stride();
    for line in 0..h {
        let Some(row) = src.get(line * stride..line * stride + cw * pg) else { break };
        let yo = line * w;
        let co = line * cw;
        for (i, p) in row.chunks_exact(pg).enumerate() {
            let [cb, y0, cr, y1] = if pg == 5 {
                let v = ((p[0] as u64) << 32) | ((p[1] as u64) << 24) | ((p[2] as u64) << 16) | ((p[3] as u64) << 8) | p[4] as u64;
                [(v >> 30) as u16 & 0x3ff, (v >> 20) as u16 & 0x3ff, (v >> 10) as u16 & 0x3ff, v as u16 & 0x3ff]
            } else {
                [(p[0] as u16) << 2, (p[1] as u16) << 2, (p[2] as u16) << 2, (p[3] as u16) << 2]
            };
            if ten_bit {
                let y = (yo + 2 * i) * 2;
                y_plane[y..y + 2].copy_from_slice(&y0.to_le_bytes());
                y_plane[y + 2..y + 4].copy_from_slice(&y1.to_le_bytes());
                let c = (co + i) * 2;
                cb_plane[c..c + 2].copy_from_slice(&cb.to_le_bytes());
                cr_plane[c..c + 2].copy_from_slice(&cr.to_le_bytes());
            } else {
                // 10 → 8 bit, rounded.
                let r8 = |v: u16| ((v + 2) >> 2).min(255) as u8;
                y_plane[yo + 2 * i] = r8(y0);
                y_plane[yo + 2 * i + 1] = r8(y1);
                cb_plane[co + i] = r8(cb);
                cr_plane[co + i] = r8(cr);
            }
        }
    }
}

// ---------------------------------------------------------------- presets

/// Encoder for a record preset on a given input (DNxHD class / ProRes profile).
pub fn encoding_for(
    video_codec: &str,
    video_preset: &str,
    label: &str,
    video_bitrate: &str,
    format: Option<&roc_pipelines::InputFormat>,
) -> Result<Encoding> {
    let codec = video_codec.to_ascii_lowercase();
    let class_src = if video_preset.trim().is_empty() { label } else { video_preset };
    if codec.contains("dnx") {
        let fmt = format.ok_or_else(|| anyhow!("no input format yet — wait for picture before DNxHD REC"))?;
        let class = roc_pipelines::DnxhdClass::parse(class_src, roc_pipelines::parse_bitrate(video_bitrate));
        let op = roc_pipelines::resolve_dnxhd(fmt, class)?;
        let ten_bit = class == roc_pipelines::DnxhdClass::Hqx;
        if ten_bit && fmt.bit_depth < 10 {
            bail!("DNxHD HQX needs a 10-bit source (input is {}-bit); use SQ or HQ", fmt.bit_depth);
        }
        let mbps = op.bitrate / 1_000_000;
        Ok(Encoding {
            video_args: vec!["-c:v".into(), "dnxhd".into(), "-b:v".into(), format!("{mbps}M")],
            ten_bit,
            container: Container::Mxf,
            label: op.label,
        })
    } else if codec.contains("prores") {
        let (n, name) = match roc_config::parse_prores_profile(class_src) {
            "proxy" => (0, "ProRes 422 Proxy"),
            "lt" => (1, "ProRes 422 LT"),
            "hq" | "4444" | "4444xq" => (3, "ProRes 422 HQ"),
            _ => (2, "ProRes 422"),
        };
        Ok(Encoding {
            video_args: vec![
                "-c:v".into(),
                "prores_aw".into(),
                "-profile:v".into(),
                n.to_string(),
                "-vendor".into(),
                "apl0".into(),
            ],
            ten_bit: true,
            container: Container::Mov,
            label: name.into(),
        })
    } else {
        bail!("{video_codec} is not a mezz codec")
    }
}

struct MezzRec(Recording);

impl roc_pipelines::MezzRecording for MezzRec {
    fn stop(&self, at_tai_ns: Option<u128>) {
        self.0.stop(at_tai_ns);
    }

    fn wait(&self, timeout: Duration) -> Result<()> {
        self.0.wait(timeout)
    }

    fn status_json(&self) -> String {
        serde_json::to_string(&self.0.stats()).unwrap_or_default()
    }
}

/// `roc_pipelines::set_st2110_mezz_recorder` target.
pub fn start_mezz(req: roc_pipelines::MezzRequest) -> Result<Box<dyn roc_pipelines::MezzRecording>> {
    let encoding = encoding_for(&req.video_codec, &req.video_preset, &req.label, &req.video_bitrate, req.format.as_ref())?;
    let rec = start(Spec {
        device: req.device,
        channel_id: req.channel_id,
        path: req.path,
        encoding,
        start_at_tai_ns: req.start_at_tai_ns,
    })?;
    Ok(Box::new(MezzRec(rec)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const R25: Rate = Rate { num: 25, den: 1 };

    #[test]
    fn frames_and_samples_line_up() {
        // 25 fps: 1920 samples per frame, frame n at n × 40 ms.
        assert_eq!(R25.sample_of(10), 19_200);
        assert_eq!(R25.frame_time(25), NS);
        assert_eq!(R25.frame_at_or_after(NS), 25);
        assert_eq!(R25.frame_at_or_after(NS + 1), 26);
        assert_eq!(R25.frame_near(NS + 19_000_000), 25);
        assert_eq!(R25.frame_near(NS + 21_000_000), 26);
        // 29.97: 8008 samples per 5 frames.
        let r = Rate { num: 30000, den: 1001 };
        assert_eq!(r.sample_of(5) - r.sample_of(0), 8008);
    }

    #[test]
    fn rtp_time_unwraps_to_absolute() {
        let tai: u128 = 1_765_000_000_123_456_789;
        let now90 = tai * 90_000 / NS;
        let ts = (now90 - 3600) as u32; // 40 ms ago
        assert_eq!(unwrap_ts(ts, 90_000, tai), Some(now90 - 3600));
        // Ten seconds old: not plausible.
        assert_eq!(unwrap_ts((now90 - 900_000) as u32, 90_000, tai), None);
    }

    #[test]
    fn timecode_is_time_of_day() {
        // Frame at TAI 37 s after midnight UTC (1970-01-02), offset 0 → 00:00:00:00.
        let day = 86_400u128;
        let n = (day + 37) * 25;
        assert_eq!(timecode(n, 25, 1, 0), "00:00:00:00");
        assert_eq!(timecode(n + 3 * 25 + 7, 25, 1, 3600), "01:00:03:07");
        // 50p counts 0–49.
        assert_eq!(timecode((day + 37) * 50 + 49, 50, 1, 0), "00:00:00:49");
        // 29.97 DF: one minute of real frames (1798) after midnight is 00:01:00;02.
        let r = Rate { num: 30000, den: 1001 };
        let mid = r.frame_at_or_after((day + 37) * NS);
        let tc = timecode(mid + 1800, 30000, 1001, 0);
        assert!(tc.starts_with("00:01:00;0"), "{tc}");
    }

    #[test]
    fn unpacks_10bit_pgroups() {
        let fmt = VideoFormat {
            width: 4,
            height: 1,
            rate_num: 25,
            rate_den: 1,
            interlaced: false,
            depth: 10,
            colorimetry: "BT709".into(),
            tcs: "SDR".into(),
        };
        let pg = |cb: u64, y0: u64, cr: u64, y1: u64| {
            let v = (cb << 30) | (y0 << 20) | (cr << 10) | y1;
            [(v >> 32) as u8, (v >> 24) as u8, (v >> 16) as u8, (v >> 8) as u8, v as u8]
        };
        let mut src = vec![0u8; fmt.frame_bytes()];
        src[..5].copy_from_slice(&pg(512, 64, 600, 940));
        src[5..10].copy_from_slice(&pg(100, 200, 300, 1023));
        let mut out = Vec::new();
        unpack_planar(&fmt, &src, true, &mut out);
        let u16s: Vec<u16> = out.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
        assert_eq!(u16s, vec![64, 940, 200, 1023, 512, 100, 600, 300]);
        unpack_planar(&fmt, &src, false, &mut out);
        assert_eq!(out, vec![16, 235, 50, 255, 128, 25, 150, 75]);
    }
}
