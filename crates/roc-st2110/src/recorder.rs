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
/// Received frames waiting for the unpacker (each holds a receive buffer).
const VIDEO_PIPE_FRAMES: usize = 4;
/// Unpacked frames waiting for ffmpeg (own memory, recycled): absorbs
/// encoder hiccups (start-up, load) of up to about a second.
const PLANAR_QUEUE: usize = 50;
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
/// A recording on an input of known format starts this far ahead, so
/// ffmpeg is running when its first frame arrives.
const START_LEAD_NS: u128 = 120_000_000;
/// Threads unpacking one frame (2110 pgroups → planar).
const UNPACK_THREADS: usize = 4;
/// Threads per encoder (ffmpeg's automatic choice is slow for DNxHD).
pub const ENCODER_THREADS: u32 = 8;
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
    /// Frames dropped because the writer could not keep up (filled with the
    /// previous frame; also counted in `repeated`).
    pub overload: u64,
    /// Frames not handed over (recorder thread busy). Inside the recording
    /// they show up as `repeated`; before its start they do not matter.
    pub handover_dropped: u64,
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
}

struct Ctl {
    device: u32,
    tx: SyncSender<Msg>,
    inflight: AtomicUsize,
    stats: Mutex<Stats>,
    done: Mutex<Option<Result<(), String>>>,
    done_cv: Condvar,
    stop_sent: AtomicBool,
    /// Stop request (`Some(at)`), picked up by the recorder loop. Not sent through
    /// the queue: a full queue (ffmpeg behind) must never block the caller, who may
    /// hold the pipeline locks.
    stop_at: Mutex<Option<Option<u128>>>,
}

static RECS: LazyLock<Mutex<HashMap<u32, Vec<Arc<Ctl>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static ANY: AtomicBool = AtomicBool::new(false);
/// CPUs recordings must not use (receive / transmit workers), with their
/// hyperthread siblings.
static RESERVED: LazyLock<Mutex<Vec<u32>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// At start-up: the receive / transmit worker CPUs.
pub fn set_reserved_cpus(cpus: Vec<u32>) {
    let mut all = Vec::new();
    for c in cpus {
        all.push(c);
        let list = std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{c}/topology/thread_siblings_list")).unwrap_or_default();
        all.extend(parse_cpu_list(list.trim()));
    }
    all.sort_unstable();
    all.dedup();
    tracing::info!(cpus = ?all, "recordings avoid these CPUs");
    *RESERVED.lock() = all;
    // Not only recordings: no other thread (tokio, GStreamer, CUDA, ...) may
    // share a core with a busy-polling receive / transmit worker. Without
    // isolcpus the scheduler put channel start-up threads there and the
    // receive workers fell behind (input packets lost with no NIC drop).
    let moved = sweep_off_reserved_cpus();
    tracing::info!(threads_moved = moved, "ST 2110: threads kept off the receive / transmit CPUs");
    static GUARD: AtomicBool = AtomicBool::new(false);
    if !GUARD.swap(true, Ordering::SeqCst) {
        let _ = std::thread::Builder::new().name("cpu-guard".into()).spawn(|| {
            run_off_reserved_cpus();
            let (mut moved, mut since) = (0usize, std::time::Instant::now());
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                moved += sweep_off_reserved_cpus();
                if since.elapsed() >= std::time::Duration::from_secs(60) {
                    if moved > 0 {
                        tracing::info!(threads_moved = moved, "ST 2110: threads moved off the receive / transmit CPUs (last minute)");
                    }
                    (moved, since) = (0, std::time::Instant::now());
                }
            }
        });
    }
}

/// Take the reserved CPUs away from every thread of this process that may
/// run on them, except the receive / transmit workers (`st2110-rx<n>` /
/// `st2110-tx<n>`, which pin themselves). A thread pinned to one reserved
/// CPU that is not a worker (started from one) gets all other online CPUs.
/// Returns how many threads were changed.
pub(crate) fn sweep_off_reserved_cpus() -> usize {
    let reserved = RESERVED.lock().clone();
    if reserved.is_empty() {
        return 0;
    }
    sweep_threads(&reserved)
}

#[cfg(target_os = "linux")]
fn sweep_threads(reserved: &[u32]) -> usize {
    let online = std::fs::read_to_string("/sys/devices/system/cpu/online").unwrap_or_default();
    let others: Vec<u32> = parse_cpu_list(online.trim()).into_iter().filter(|c| !reserved.contains(c)).collect();
    if others.is_empty() {
        return 0;
    }
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else { return 0 };
    let size = std::mem::size_of::<libc::cpu_set_t>();
    let fits = |c: u32| (c as usize) < libc::CPU_SETSIZE as usize;
    // The workers pin themselves (st2110-rx3, st2110-tx0, ...): never touched,
    // not even before they pin (the sweep could undo the pin).
    let worker = |name: &str| {
        ["st2110-rx", "st2110-tx"].iter().any(|p| {
            name.strip_prefix(p).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
    };
    let mut changed = 0;
    for t in tasks.flatten() {
        let Some(tid) = t.file_name().to_str().and_then(|s| s.parse::<libc::pid_t>().ok()) else { continue };
        let name = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
        if worker(name.trim()) {
            continue;
        }
        // SAFETY: affinity calls on a thread of this process with locally built sets.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            if libc::sched_getaffinity(tid, size, &mut set) != 0 {
                continue;
            }
            if !reserved.iter().any(|&c| fits(c) && libc::CPU_ISSET(c as usize, &set)) {
                continue;
            }
            if libc::CPU_COUNT(&set) == 1 {
                set = std::mem::zeroed();
                for &c in others.iter().filter(|&&c| fits(c)) {
                    libc::CPU_SET(c as usize, &mut set);
                }
            } else {
                for &c in reserved.iter().filter(|&&c| fits(c)) {
                    libc::CPU_CLR(c as usize, &mut set);
                }
            }
            if libc::CPU_COUNT(&set) > 0 && libc::sched_setaffinity(tid, size, &set) == 0 {
                changed += 1;
            }
        }
    }
    changed
}

#[cfg(not(target_os = "linux"))]
fn sweep_threads(_reserved: &[u32]) -> usize {
    0
}

/// `0-3,8,10-11` → [0, 1, 2, 3, 8, 10, 11].
fn parse_cpu_list(s: &str) -> Vec<u32> {
    let mut v = Vec::new();
    for part in s.split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                    v.extend(a..=b);
                }
            }
            None => v.extend(part.trim().parse::<u32>().ok()),
        }
    }
    v
}

/// Keep the calling thread (and every thread / process it starts) off the
/// reserved CPUs.
pub(crate) fn avoid_reserved_cpus() {
    let reserved = RESERVED.lock().clone();
    if reserved.is_empty() {
        return;
    }
    #[cfg(target_os = "linux")]
    // SAFETY: affinity of the calling thread with a locally built set.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return;
        }
        for c in reserved {
            libc::CPU_CLR(c as usize, &mut set);
        }
        if libc::CPU_COUNT(&set) > 0 {
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
        }
    }
}

/// Move the calling thread to every online CPU except the reserved ones,
/// whatever its current affinity (a thread started from a pinned worker
/// inherits that worker's single CPU, which `avoid_reserved_cpus` would keep).
pub(crate) fn run_off_reserved_cpus() {
    let reserved = RESERVED.lock().clone();
    let online = std::fs::read_to_string("/sys/devices/system/cpu/online").unwrap_or_default();
    let cpus: Vec<u32> = parse_cpu_list(online.trim()).into_iter().filter(|c| !reserved.contains(c)).collect();
    if cpus.is_empty() {
        return;
    }
    #[cfg(target_os = "linux")]
    // SAFETY: affinity of the calling thread with a locally built set.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for c in cpus {
            if (c as usize) < libc::CPU_SETSIZE as usize {
                libc::CPU_SET(c as usize, &mut set);
            }
        }
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

/// Last format seen per device (so the receive worker does not clone it per frame).
static FMTS: LazyLock<Mutex<HashMap<u32, Arc<VideoFormat>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn tai_now() -> u128 {
    crate::clock::tai_now_ns().unwrap_or(0)
}

/// The receive path's current format of `device` (about once a second), so
/// a recording can start ffmpeg before its first frame.
pub fn note_format(device: u32, fmt: &VideoFormat) {
    let mut f = FMTS.lock();
    if f.get(&device).is_none_or(|a| a.as_ref() != fmt) {
        f.insert(device, Arc::new(fmt.clone()));
    }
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
            c.stats.lock().handover_dropped += 1;
            continue;
        }
        let m = Msg::Video { fmt: fmt.clone(), ts: rtp_ts, tai, frame: frame.clone() };
        match c.tx.try_send(m) {
            Ok(()) => {
                c.inflight.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) => c.stats.lock().handover_dropped += 1,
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
            *self.ctl.stop_at.lock() = Some(at_tai_ns);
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
        stop_at: Mutex::new(None),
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
            avoid_reserved_cpus();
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
    child: Proc,
    vtx: Option<SyncSender<VMsg>>,
    /// Video the writer has not taken yet.
    backlog: VecDeque<VMsg>,
    atx: Option<SyncSender<Vec<u8>>>,
    writers: Vec<std::thread::JoinHandle<()>>,
    /// Next frame / sample to write (absolute numbers).
    n_next: u128,
    s_next: u128,
    /// First sample of the recording.
    s0: u128,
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
        // Known format: start ffmpeg now, on a frame a little ahead.
        let known = FMTS.lock().get(&device).cloned();
        if let Some(fmt) = known {
            let rate = Rate::of(&fmt);
            let soon = tai_now() + START_LEAD_NS;
            let at = self.spec.start_at_tai_ns.map_or(soon, |t| t.max(soon));
            self.begin(fmt, rate.frame_at_or_after(at))?;
        }
        loop {
            let busy = self.run.as_ref().is_some_and(|r| !r.backlog.is_empty());
            let wait = if busy { Duration::from_millis(2) } else { Duration::from_millis(100) };
            match self.rx.recv_timeout(wait) {
                Ok(Msg::Video { fmt, ts, tai, frame }) => {
                    self.ctl.inflight.fetch_sub(1, Ordering::Relaxed);
                    self.video(fmt, ts, tai, frame)?;
                }
                Ok(Msg::Audio { ts, tai, pcm }) => self.audio(ts, tai, pcm)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => self.request_stop(None),
            }
            let stop = self.ctl.stop_at.lock().take();
            if let Some(at) = stop {
                self.request_stop(at);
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
            // Before the first frame: not yet in the recording.
            if r.have_frame {
                self.ctl.stats.lock().late += 1;
            }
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
        if n > r.n_next && !r.have_frame {
            // The first frame came late: it also fills the slots before it
            // (the timecode and audio start at the planned frame).
            let gap = n - r.n_next;
            queue_video(r, VMsg::Frame(frame.clone()))?;
            queue_video(r, VMsg::Repeat(gap as u64 - 1))?;
            r.have_frame = true;
            self.ctl.stats.lock().repeated += gap as u64;
        }
        r.n_next = n;
        if r.backlog.len() >= VIDEO_BACKLOG && r.have_frame {
            // Writer far behind: this slot repeats the previous frame.
            drop(frame);
            queue_video(r, VMsg::Repeat(1))?;
            let mut st = self.ctl.stats.lock();
            st.overload += 1;
            st.repeated += 1;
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
        let (child, stdin, audio_pipe, err) = spawn_ffmpeg(&args)?;
        {
            let ctl = self.ctl.clone();
            let device = self.spec.device;
            std::thread::Builder::new()
                .name(format!("rec-{device}-log"))
                .spawn(move || {
                    for line in BufReader::new(err).lines().map_while(|l| l.ok()) {
                        // `-timecode` also sets an MPEG GOP option nobody uses.
                        if line.contains("gop_timecode") {
                            continue;
                        }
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
            let (ptx, prx) = sync_channel::<Planar>(PLANAR_QUEUE);
            let free: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
            let fmt = fmt.clone();
            let ten = enc.ten_bit;
            let f2 = free.clone();
            writers.push(
                std::thread::Builder::new()
                    .name(format!("rec-{}-u", self.spec.device))
                    .spawn(move || unpacker(&fmt, ten, vrx, ptx, &f2))
                    .context("spawn unpacker")?,
            );
            let ctl = self.ctl.clone();
            writers.push(
                std::thread::Builder::new()
                    .name(format!("rec-{}-v", self.spec.device))
                    .spawn(move || video_writer(prx, stdin, &free, &ctl))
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
            s0,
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
                r.child.kill();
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
            handover_dropped = st.handover_dropped,
            audio_filled = st.audio_filled,
            audio_late = st.audio_late,
            timecode = ?st.start_tc,
            "mezz recording closed"
        );
        if status != 0 {
            bail!("ffmpeg exited with status {status} ({})", st.ffmpeg.unwrap_or_default());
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
        // Before the start is not late, just not ours.
        if s + len > r.s0 {
            ctl.stats.lock().audio_late += 1;
        }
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

/// ffmpeg child process (spawned without fork: see `spawn_ffmpeg`).
struct Proc {
    pid: i32,
}

impl Proc {
    /// Exit status once it has exited (non-zero / signal = failure).
    fn try_wait(&mut self) -> Result<Option<i32>> {
        #[cfg(unix)]
        {
            let mut st = 0;
            // SAFETY: waitpid on our own child.
            let r = unsafe { libc::waitpid(self.pid, &mut st, libc::WNOHANG) };
            if r < 0 {
                bail!("waitpid: {}", std::io::Error::last_os_error());
            }
            if r == 0 {
                return Ok(None);
            }
            Ok(Some(if libc::WIFEXITED(st) { libc::WEXITSTATUS(st) } else { 128 + libc::WTERMSIG(st) }))
        }
        #[cfg(not(unix))]
        Ok(Some(1))
    }

    fn kill(&mut self) {
        #[cfg(unix)]
        // SAFETY: signal to our own child.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
            libc::waitpid(self.pid, std::ptr::null_mut(), 0);
        }
    }
}

#[cfg(unix)]
extern "C" {
    // glibc ≥ 2.34.
    fn posix_spawn_file_actions_addclosefrom_np(fa: *mut libc::posix_spawn_file_actions_t, from: libc::c_int) -> libc::c_int;
}

/// Start ffmpeg: video on stdin, audio on fd 3, stderr back to us, every
/// other fd of the engine (DPDK memfds, sockets) closed. `posix_spawn`
/// (vfork-style) instead of fork: copying the page tables of this process
/// (hugepages, ~10 GB mapped) took ~200 ms and stalls it.
#[cfg(unix)]
fn spawn_ffmpeg(args: &[String]) -> Result<(Proc, std::fs::File, std::fs::File, std::fs::File)> {
    use std::ffi::CString;
    use std::os::unix::io::FromRawFd;

    fn pipe() -> Result<(i32, i32)> {
        let mut fds = [0i32; 2];
        // SAFETY: pipe creation into a local array.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            bail!("pipe: {}", std::io::Error::last_os_error());
        }
        // Keep child ends off 0–3 so dup2 onto them always clears close-on-exec.
        for fd in fds.iter_mut() {
            if *fd <= 3 {
                // SAFETY: duplicate to a free fd ≥ 10, close the low one.
                let n = unsafe { libc::fcntl(*fd, libc::F_DUPFD_CLOEXEC, 10) };
                unsafe { libc::close(*fd) };
                *fd = n;
            }
        }
        Ok((fds[0], fds[1]))
    }
    let (vr, vw) = pipe()?;
    let (ar, aw) = pipe()?;
    let (er, ew) = pipe()?;
    let argv: Vec<CString> = std::iter::once("ffmpeg".to_string())
        .chain(args.iter().cloned())
        .map(|a| CString::new(a).map_err(|e| anyhow!("ffmpeg arg: {e}")))
        .collect::<Result<_>>()?;
    let envp: Vec<CString> = std::env::vars_os()
        .filter_map(|(k, v)| {
            let mut kv = k.into_encoded_bytes();
            kv.push(b'=');
            kv.extend(v.into_encoded_bytes());
            CString::new(kv).ok()
        })
        .collect();
    let mut argv_p: Vec<*mut libc::c_char> = argv.iter().map(|c| c.as_ptr() as *mut _).collect();
    argv_p.push(std::ptr::null_mut());
    let mut envp_p: Vec<*mut libc::c_char> = envp.iter().map(|c| c.as_ptr() as *mut _).collect();
    envp_p.push(std::ptr::null_mut());
    let devnull = CString::new("/dev/null").expect("static");
    let file = CString::new("ffmpeg").expect("static");
    let mut pid: libc::pid_t = 0;
    // SAFETY: standard posix_spawn setup with locally owned, initialised
    // structures, destroyed before return.
    let rc = unsafe {
        let mut fa: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        let mut at: libc::posix_spawnattr_t = std::mem::zeroed();
        libc::posix_spawn_file_actions_init(&mut fa);
        libc::posix_spawnattr_init(&mut at);
        libc::posix_spawn_file_actions_adddup2(&mut fa, vr, 0);
        libc::posix_spawn_file_actions_addopen(&mut fa, 1, devnull.as_ptr(), libc::O_WRONLY, 0);
        libc::posix_spawn_file_actions_adddup2(&mut fa, ew, 2);
        libc::posix_spawn_file_actions_adddup2(&mut fa, ar, 3);
        posix_spawn_file_actions_addclosefrom_np(&mut fa, 4);
        // Default signal mask and SIGPIPE in the child.
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        let mut def: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut def);
        libc::sigaddset(&mut def, libc::SIGPIPE);
        libc::posix_spawnattr_setsigmask(&mut at, &empty);
        libc::posix_spawnattr_setsigdefault(&mut at, &def);
        libc::posix_spawnattr_setflags(&mut at, (libc::POSIX_SPAWN_SETSIGMASK | libc::POSIX_SPAWN_SETSIGDEF) as _);
        let rc = libc::posix_spawnp(&mut pid, file.as_ptr(), &fa, &at, argv_p.as_ptr(), envp_p.as_ptr());
        libc::posix_spawn_file_actions_destroy(&mut fa);
        libc::posix_spawnattr_destroy(&mut at);
        rc
    };
    // SAFETY: our copies of the child's ends.
    unsafe {
        libc::close(vr);
        libc::close(ar);
        libc::close(ew);
    }
    // SAFETY: we own these fds from here on.
    let (video, audio, err) = unsafe {
        (std::fs::File::from_raw_fd(vw), std::fs::File::from_raw_fd(aw), std::fs::File::from_raw_fd(er))
    };
    if rc != 0 {
        bail!("start ffmpeg: {}", std::io::Error::from_raw_os_error(rc));
    }
    // Bigger pipes: fewer wake-ups for 4–8 MB frames.
    // SAFETY: fcntl on fds we own.
    unsafe {
        libc::fcntl(vw, libc::F_SETPIPE_SZ, 1 << 20);
        libc::fcntl(aw, libc::F_SETPIPE_SZ, 1 << 20);
    }
    // Recordings yield to the engine's own (live) work.
    // SAFETY: priority of our own child.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, 5);
    }
    Ok((Proc { pid }, video, audio, err))
}

#[cfg(not(unix))]
fn spawn_ffmpeg(_args: &[String]) -> Result<(Proc, std::fs::File, std::fs::File, std::fs::File)> {
    bail!("mezz recording needs Linux")
}

enum Planar {
    Frame(Vec<u8>),
    Repeat(u64),
}

/// Received frames → planar buffers (from `free`); the receive buffer goes
/// back to its pool right away.
fn unpacker(fmt: &VideoFormat, ten_bit: bool, rx: Receiver<VMsg>, tx: SyncSender<Planar>, free: &Mutex<Vec<Vec<u8>>>) {
    for m in rx {
        let out = match m {
            VMsg::Frame(f) => {
                let mut buf = free.lock().pop().unwrap_or_default();
                unpack_planar(fmt, (*f).as_ref(), ten_bit, &mut buf);
                drop(f);
                Planar::Frame(buf)
            }
            VMsg::Repeat(k) => Planar::Repeat(k),
        };
        if tx.send(out).is_err() {
            return;
        }
    }
}

/// Planar frames → ffmpeg; a repeat writes the last frame again.
fn video_writer(rx: Receiver<Planar>, mut out: std::fs::File, free: &Mutex<Vec<Vec<u8>>>, ctl: &Ctl) {
    let mut last: Option<Vec<u8>> = None;
    for m in rx {
        let res = match m {
            Planar::Frame(buf) => {
                let r = out.write_all(&buf);
                if let Some(old) = last.replace(buf) {
                    let mut f = free.lock();
                    if f.len() < 8 {
                        f.push(old);
                    }
                }
                r
            }
            Planar::Repeat(k) => match &last {
                Some(buf) => (0..k).try_for_each(|_| out.write_all(buf)),
                None => Ok(()),
            },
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
/// (10-bit values) or 8-bit. Bands of lines in parallel.
pub fn unpack_planar(fmt: &VideoFormat, src: &[u8], ten_bit: bool, out: &mut Vec<u8>) {
    let w = fmt.width as usize;
    let h = fmt.height as usize;
    let cw = w / 2;
    let bps = if ten_bit { 2 } else { 1 };
    let (y_len, c_len) = (w * h * bps, cw * h * bps);
    out.resize(y_len + 2 * c_len, 0);
    let (y_plane, rest) = out.split_at_mut(y_len);
    let (cb_plane, cr_plane) = rest.split_at_mut(c_len);
    let bands = if h >= 64 { UNPACK_THREADS } else { 1 };
    let lines = h.div_ceil(bands).max(1);
    std::thread::scope(|sc| {
        let ys = y_plane.chunks_mut(lines * w * bps);
        let cbs = cb_plane.chunks_mut(lines * cw * bps);
        let crs = cr_plane.chunks_mut(lines * cw * bps);
        for (k, ((y, cb), cr)) in ys.zip(cbs).zip(crs).enumerate() {
            let first = k * lines;
            if k + 1 == bands.min(h.div_ceil(lines)) {
                unpack_lines(fmt, src, ten_bit, first, y, cb, cr);
            } else {
                sc.spawn(move || unpack_lines(fmt, src, ten_bit, first, y, cb, cr));
            }
        }
    });
}

/// Lines `first..` (as many as `y` holds) into the given plane slices.
fn unpack_lines(fmt: &VideoFormat, src: &[u8], ten_bit: bool, first: usize, y_plane: &mut [u8], cb_plane: &mut [u8], cr_plane: &mut [u8]) {
    let w = fmt.width as usize;
    let cw = w / 2;
    let bps = if ten_bit { 2 } else { 1 };
    let n = y_plane.len() / (w * bps).max(1);
    let (pg, _) = fmt.pgroup();
    let stride = fmt.stride();
    for l in 0..n {
        let line = first + l;
        let Some(row) = src.get(line * stride..line * stride + cw * pg) else { break };
        let yo = l * w;
        let co = l * cw;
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
            video_args: vec![
                "-c:v".into(),
                "dnxhd".into(),
                "-b:v".into(),
                format!("{mbps}M"),
                "-threads".into(),
                ENCODER_THREADS.to_string(),
            ],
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
                "-threads".into(),
                ENCODER_THREADS.to_string(),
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
    fn cpu_lists_parse() {
        assert_eq!(parse_cpu_list("34,98"), vec![34, 98]);
        assert_eq!(parse_cpu_list("0-3,8"), vec![0, 1, 2, 3, 8]);
        assert_eq!(parse_cpu_list(""), Vec::<u32>::new());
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

    #[test]
    fn parallel_unpack_matches_line_by_line() {
        let fmt = VideoFormat {
            width: 64,
            height: 101,
            rate_num: 25,
            rate_den: 1,
            interlaced: true,
            depth: 10,
            colorimetry: "BT709".into(),
            tcs: "SDR".into(),
        };
        let src: Vec<u8> = (0..fmt.frame_bytes()).map(|i| (i * 7 + i / 13) as u8).collect();
        let mut par = Vec::new();
        unpack_planar(&fmt, &src, true, &mut par);
        let (w, h, cw) = (64usize, 101usize, 32usize);
        let mut seq = vec![0u8; (w * h + 2 * cw * h) * 2];
        let (y, rest) = seq.split_at_mut(w * h * 2);
        let (cb, cr) = rest.split_at_mut(cw * h * 2);
        unpack_lines(&fmt, &src, true, 0, y, cb, cr);
        assert_eq!(par, seq);
    }
}
