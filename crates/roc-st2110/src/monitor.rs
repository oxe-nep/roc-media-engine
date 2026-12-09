//! Audio monitor: meters for one input's first 16 channels, on demand.
//!
//! The receive worker offers every assembled chunk (`offer`); only inputs
//! someone watches (`subscribe`) get a copy, sent to that input's meter
//! thread, so metering never runs on a receive core. The meter thread
//! publishes a `Frame` every 20 ms (50/s):
//!
//! - per channel: sample peak and true peak (ITU-R BS.1770, 4× oversampled)
//!   since the last frame, dBFS / dBTP; ballistics and hold are the client's
//! - the program (mono, stereo or 5.1 from a chosen first channel): EBU R128
//!   momentary, short-term, integrated, loudness range and max true peak;
//!   integration can be stopped, started and reset (shared by all viewers,
//!   like a hardware meter)
//! - phase correlation of the 8 channel pairs (1/2 … 15/16)
//! - decimated samples of all channels for the goniometer (each viewer
//!   picks its own pair)

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use ebur128::{Channel, EbuR128, Mode};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast;

use crate::audio::{CHUNK, MON_CHANNELS};

/// Chunks (5 ms) per published frame.
const FRAME_CHUNKS: u32 = 4;
/// Every Nth sample frame goes to the goniometer (16 kHz of points).
const GONIO_STEP: usize = 3;
const PAIRS: usize = MON_CHANNELS / 2;
/// Meter thread lingers this long after the last viewer left.
const IDLE_STOP: Duration = Duration::from_secs(3);
/// Correlation smoothing per frame (≈ 100 ms time constant at 50/s).
const CORR_ALPHA: f64 = 0.2;

struct Chunk {
    kept: usize,
    samples: Vec<i32>,
}

struct Feed {
    tx: SyncSender<Chunk>,
    /// Chunks not delivered because the meter thread was behind.
    dropped: Arc<AtomicU64>,
}

static FEEDS: LazyLock<Mutex<HashMap<u32, Feed>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static ANY: AtomicBool = AtomicBool::new(false);
static MONITORS: LazyLock<Mutex<HashMap<u32, Arc<Monitor>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// From a receive worker: one chunk of `device` (`CHUNK` × `MON_CHANNELS`
/// interleaved, `kept` of them carry source channels). Cheap when nobody
/// watches this input.
pub fn offer(device: u32, kept: usize, full: &[i32]) {
    if !ANY.load(Ordering::Relaxed) {
        return;
    }
    let feeds = FEEDS.lock();
    if let Some(f) = feeds.get(&device) {
        // Full = the meter thread fell behind; it shows as a gap, never stalls receive.
        if f.tx.try_send(Chunk { kept, samples: full.to_vec() }).is_err() {
            f.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Layout {
    #[serde(rename = "mono")]
    Mono,
    #[serde(rename = "stereo")]
    Stereo,
    #[serde(rename = "5.1")]
    Surround51,
}

/// The channels loudness is measured on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Program {
    pub layout: Layout,
    /// First channel, 0-based.
    pub first: usize,
}

impl Default for Program {
    fn default() -> Self {
        Program { layout: Layout::Stereo, first: 0 }
    }
}

impl Program {
    fn width(&self) -> usize {
        match self.layout {
            Layout::Mono => 1,
            Layout::Stereo => 2,
            Layout::Surround51 => 6,
        }
    }

    /// Clamped so every channel exists.
    pub fn clamped(mut self) -> Self {
        self.first = self.first.min(MON_CHANNELS - self.width());
        self
    }

    /// BS.1770 weighting: 5.1 is L R C LFE Ls Rs (LFE not counted).
    fn map(&self) -> Vec<Channel> {
        match self.layout {
            Layout::Mono => vec![Channel::Center],
            Layout::Stereo => vec![Channel::Left, Channel::Right],
            Layout::Surround51 => vec![
                Channel::Left,
                Channel::Right,
                Channel::Center,
                Channel::Unused,
                Channel::LeftSurround,
                Channel::RightSurround,
            ],
        }
    }
}

struct Control {
    program: Program,
    running: bool,
    /// Bumped by reset / program change; the meter thread follows.
    generation: u64,
}

/// One watched input.
pub struct Monitor {
    device: u32,
    tx: broadcast::Sender<Arc<Frame>>,
    control: Mutex<Control>,
}

impl Monitor {
    pub fn device(&self) -> u32 {
        self.device
    }

    pub fn program(&self) -> Program {
        self.control.lock().program
    }

    pub fn set_program(&self, p: Program) {
        let mut c = self.control.lock();
        let p = p.clamped();
        if c.program != p {
            c.program = p;
            c.generation += 1;
        }
    }

    pub fn set_running(&self, on: bool) {
        self.control.lock().running = on;
    }

    /// Clear integrated loudness, LRA and the maxima.
    pub fn reset(&self) {
        self.control.lock().generation += 1;
    }
}

/// Watch `device`: the monitor (shared by all viewers of it) and its frames.
pub fn subscribe(device: u32) -> (Arc<Monitor>, broadcast::Receiver<Arc<Frame>>) {
    let mut mons = MONITORS.lock();
    if let Some(m) = mons.get(&device) {
        return (m.clone(), m.tx.subscribe());
    }
    let (tx, rx) = broadcast::channel(16);
    let mon = Arc::new(Monitor {
        device,
        tx,
        control: Mutex::new(Control { program: Program::default(), running: true, generation: 0 }),
    });
    mons.insert(device, mon.clone());
    // ~320 ms of chunks.
    let (ftx, frx) = sync_channel(64);
    let dropped = Arc::new(AtomicU64::new(0));
    FEEDS.lock().insert(device, Feed { tx: ftx, dropped: dropped.clone() });
    ANY.store(true, Ordering::Relaxed);
    let m = mon.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("audio-mon-{device}"))
        .spawn(move || run(m, frx, dropped));
    if let Err(e) = spawned {
        tracing::error!(device, error = %e, "audio monitor: thread spawn failed");
    }
    (mon, rx)
}

/// One published measurement.
pub struct Frame {
    /// Source channels present (≤ 16); `false` signal = no audio arriving.
    pub channels: usize,
    pub signal: bool,
    /// dBFS / dBTP per channel since the last frame; `None` = digital silence.
    pub sample_peak: [Option<f32>; MON_CHANNELS],
    pub true_peak: [Option<f32>; MON_CHANNELS],
    pub corr: [Option<f32>; PAIRS],
    pub program: Program,
    pub running: bool,
    /// Seconds integrated.
    pub integrated_s: f64,
    pub momentary: Option<f64>,
    pub short_term: Option<f64>,
    pub integrated: Option<f64>,
    pub lra: Option<f64>,
    pub momentary_max: Option<f64>,
    pub short_term_max: Option<f64>,
    /// Program true peak since reset, dBTP.
    pub true_peak_max: Option<f64>,
    /// Chunks the meter dropped (it fell behind).
    pub dropped: u64,
    /// Goniometer samples, all channels, interleaved (top 16 bits).
    gonio: Vec<i16>,
}

fn r1(v: Option<f64>) -> Option<f64> {
    v.map(|x| (x * 10.0).round() / 10.0)
}

impl Frame {
    /// JSON for one viewer, with the goniometer points of the pair starting
    /// on channels `l` and `r` (0-based, any two): `[l, r, l, r, ...]`.
    pub fn to_json(&self, l: usize, r: usize) -> String {
        let (a, b) = (l.min(MON_CHANNELS - 1), r.min(MON_CHANNELS - 1));
        let g: Vec<i16> = self
            .gonio
            .chunks_exact(MON_CHANNELS)
            .flat_map(|f| [f[a], f[b]])
            .collect();
        let db = |v: &[Option<f32>]| -> Vec<Option<f64>> {
            v.iter().map(|x| x.map(|d| (d as f64 * 10.0).round() / 10.0)).collect()
        };
        json!({
            "t": "m",
            "ch": self.channels,
            "sig": self.signal,
            "sp": db(&self.sample_peak),
            "tp": db(&self.true_peak),
            "corr": self.corr.iter().map(|c| c.map(|x| (x as f64 * 100.0).round() / 100.0)).collect::<Vec<_>>(),
            "prog": self.program,
            "run": self.running,
            "dur": self.integrated_s.round(),
            "m": r1(self.momentary),
            "s": r1(self.short_term),
            "i": r1(self.integrated),
            "lra": r1(self.lra),
            "m_max": r1(self.momentary_max),
            "s_max": r1(self.short_term_max),
            "tp_max": r1(self.true_peak_max),
            "drop": self.dropped,
            "g": g,
        })
        .to_string()
    }
}

fn lufs(v: Result<f64, ebur128::Error>) -> Option<f64> {
    v.ok().filter(|x| x.is_finite() && *x > -70.0)
}

fn dbfs(lin: f64) -> Option<f32> {
    (lin > 0.0).then(|| (20.0 * lin.log10()) as f32)
}

struct Loudness {
    program: Program,
    /// Momentary / short-term: always fed.
    live: EbuR128,
    /// Integrated, LRA, program true peak: fed while running.
    integ: EbuR128,
    scratch: Vec<i32>,
    integrated_s: f64,
    momentary_max: Option<f64>,
    short_term_max: Option<f64>,
}

impl Loudness {
    fn new(program: Program) -> Option<Self> {
        let n = program.width() as u32;
        let mut live = EbuR128::new(n, 48_000, Mode::M | Mode::S).ok()?;
        let mut integ = EbuR128::new(n, 48_000, Mode::I | Mode::LRA | Mode::TRUE_PEAK | Mode::HISTOGRAM).ok()?;
        for (i, c) in program.map().into_iter().enumerate() {
            live.set_channel(i as u32, c).ok()?;
            integ.set_channel(i as u32, c).ok()?;
        }
        Some(Loudness {
            program,
            live,
            integ,
            scratch: Vec::with_capacity(CHUNK as usize * 6),
            integrated_s: 0.0,
            momentary_max: None,
            short_term_max: None,
        })
    }

    fn add(&mut self, samples: &[i32], running: bool) {
        let (a, w) = (self.program.first, self.program.width());
        self.scratch.clear();
        for f in samples.chunks_exact(MON_CHANNELS) {
            self.scratch.extend_from_slice(&f[a..a + w]);
        }
        let _ = self.live.add_frames_i32(&self.scratch);
        if running {
            let _ = self.integ.add_frames_i32(&self.scratch);
            self.integrated_s += CHUNK as f64 / 48_000.0;
        }
    }
}

fn max_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

fn run(mon: Arc<Monitor>, rx: Receiver<Chunk>, dropped_ctr: Arc<AtomicU64>) {
    let device = mon.device;
    tracing::info!(device, "audio monitor started");
    let mut peaks = match EbuR128::new(MON_CHANNELS as u32, 48_000, Mode::SAMPLE_PEAK | Mode::TRUE_PEAK) {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(device, error = ?e, "audio monitor: peak meter");
            return stop(&mon);
        }
    };
    let (mut program, mut generation) = {
        let c = mon.control.lock();
        (c.program, c.generation)
    };
    let mut loud = Loudness::new(program);
    let mut sp = [0f64; MON_CHANNELS];
    let mut tp = [0f64; MON_CHANNELS];
    let mut sums = [[0f64; 3]; PAIRS];
    let mut corr: [Option<f64>; PAIRS] = [None; PAIRS];
    let mut gonio: Vec<i16> = Vec::with_capacity((FRAME_CHUNKS * CHUNK) as usize / GONIO_STEP * MON_CHANNELS);
    let mut chunks = 0u32;
    let mut kept = 0usize;
    let mut last_data = Instant::now() - Duration::from_secs(1);
    let mut last_idle_frame = Instant::now();
    let mut idle_since: Option<Instant> = None;
    let mut lra_at = Instant::now();
    let mut lra = None;

    loop {
        let chunk = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(c) => Some(c),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };

        let (running, gen_now, prog_now) = {
            let c = mon.control.lock();
            (c.running, c.generation, c.program)
        };
        if gen_now != generation {
            generation = gen_now;
            if prog_now != program {
                program = prog_now;
            }
            loud = Loudness::new(program);
            lra = None;
        }

        let dropped = dropped_ctr.load(Ordering::Relaxed);
        if let Some(c) = chunk {
            last_data = Instant::now();
            kept = c.kept;
            let s = &c.samples;
            if peaks.add_frames_i32(s).is_ok() {
                for ch in 0..MON_CHANNELS {
                    sp[ch] = sp[ch].max(peaks.prev_sample_peak(ch as u32).unwrap_or(0.0));
                    tp[ch] = tp[ch].max(peaks.prev_true_peak(ch as u32).unwrap_or(0.0));
                }
            }
            for f in s.chunks_exact(MON_CHANNELS) {
                for (p, acc) in sums.iter_mut().enumerate() {
                    let l = f[2 * p] as f64 / 2_147_483_648.0;
                    let r = f[2 * p + 1] as f64 / 2_147_483_648.0;
                    acc[0] += l * r;
                    acc[1] += l * l;
                    acc[2] += r * r;
                }
            }
            for f in s.chunks_exact(MON_CHANNELS).step_by(GONIO_STEP) {
                gonio.extend(f.iter().map(|x| (x >> 16) as i16));
            }
            if let Some(l) = loud.as_mut() {
                l.add(s, running);
            }
            chunks += 1;

            if chunks >= FRAME_CHUNKS {
                let n = (FRAME_CHUNKS * CHUNK) as f64;
                let mut c_out = [None; PAIRS];
                for (p, acc) in sums.iter().enumerate() {
                    // Below about -90 dBFS on either side: no reading.
                    let quiet = acc[1] / n < 1e-9 || acc[2] / n < 1e-9;
                    let v = if quiet { None } else { Some(acc[0] / (acc[1] * acc[2]).sqrt()) };
                    corr[p] = match (corr[p], v) {
                        (Some(old), Some(new)) => Some(old + CORR_ALPHA * (new - old)),
                        (_, v) => v,
                    };
                    c_out[p] = corr[p].map(|x| x.clamp(-1.0, 1.0) as f32);
                }
                let mut frame = Frame {
                    channels: kept,
                    signal: true,
                    sample_peak: [None; MON_CHANNELS],
                    true_peak: [None; MON_CHANNELS],
                    corr: c_out,
                    program,
                    running,
                    integrated_s: 0.0,
                    momentary: None,
                    short_term: None,
                    integrated: None,
                    lra: None,
                    momentary_max: None,
                    short_term_max: None,
                    true_peak_max: None,
                    dropped,
                    gonio: std::mem::take(&mut gonio),
                };
                for ch in 0..MON_CHANNELS {
                    frame.sample_peak[ch] = dbfs(sp[ch]);
                    frame.true_peak[ch] = dbfs(tp[ch]);
                }
                if let Some(l) = loud.as_mut() {
                    let m = lufs(l.live.loudness_momentary());
                    let s = lufs(l.live.loudness_shortterm());
                    if running {
                        l.momentary_max = max_opt(l.momentary_max, m);
                        l.short_term_max = max_opt(l.short_term_max, s);
                    }
                    if lra_at.elapsed() >= Duration::from_millis(500) {
                        lra_at = Instant::now();
                        lra = l.integ.loudness_range().ok().filter(|x| x.is_finite());
                    }
                    let tpm = (0..l.program.width() as u32)
                        .filter_map(|c| l.integ.true_peak(c).ok())
                        .fold(0.0f64, f64::max);
                    frame.momentary = m;
                    frame.short_term = s;
                    frame.integrated = lufs(l.integ.loudness_global());
                    frame.lra = lra;
                    frame.momentary_max = l.momentary_max;
                    frame.short_term_max = l.short_term_max;
                    frame.true_peak_max = dbfs(tpm).map(f64::from);
                    frame.integrated_s = l.integrated_s;
                }
                let _ = mon.tx.send(Arc::new(frame));
                sp = [0.0; MON_CHANNELS];
                tp = [0.0; MON_CHANNELS];
                sums = [[0.0; 3]; PAIRS];
                chunks = 0;
            }
        } else if last_data.elapsed() > Duration::from_millis(300) && last_idle_frame.elapsed() >= Duration::from_millis(200) {
            // No audio arriving: tell viewers so meters drop out.
            last_idle_frame = Instant::now();
            let _ = mon.tx.send(Arc::new(Frame {
                channels: kept,
                signal: false,
                sample_peak: [None; MON_CHANNELS],
                true_peak: [None; MON_CHANNELS],
                corr: [None; PAIRS],
                program,
                running,
                integrated_s: loud.as_ref().map_or(0.0, |l| l.integrated_s),
                momentary: None,
                short_term: None,
                integrated: loud.as_ref().and_then(|l| lufs(l.integ.loudness_global())),
                lra,
                momentary_max: loud.as_ref().and_then(|l| l.momentary_max),
                short_term_max: loud.as_ref().and_then(|l| l.short_term_max),
                true_peak_max: None,
                dropped,
                gonio: Vec::new(),
            }));
        }

        if mon.tx.receiver_count() == 0 {
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= IDLE_STOP {
                let mut mons = MONITORS.lock();
                // Someone may have subscribed while we were deciding.
                if mon.tx.receiver_count() == 0 {
                    if mons.get(&device).is_some_and(|m| Arc::ptr_eq(m, &mon)) {
                        mons.remove(&device);
                    }
                    drop(mons);
                    break;
                }
            }
        } else {
            idle_since = None;
        }
    }
    stop(&mon);
}

fn stop(mon: &Monitor) {
    let mut feeds = FEEDS.lock();
    feeds.remove(&mon.device);
    ANY.store(!feeds.is_empty(), Ordering::Relaxed);
    let mut mons = MONITORS.lock();
    if mons.get(&mon.device).is_some_and(|m| std::ptr::eq(Arc::as_ptr(m), mon)) {
        mons.remove(&mon.device);
    }
    tracing::info!(device = mon.device, "audio monitor stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_chunk(t0: usize, amp: f64, chans: &[usize], invert_odd: bool) -> Vec<i32> {
        let mut v = vec![0i32; CHUNK as usize * MON_CHANNELS];
        for f in 0..CHUNK as usize {
            let x = amp * (2.0 * std::f64::consts::PI * 997.0 * (t0 + f) as f64 / 48_000.0).sin();
            for &c in chans {
                let s = if invert_odd && c % 2 == 1 { -x } else { x };
                v[f * MON_CHANNELS + c] = (s * 2_147_483_647.0) as i32;
            }
        }
        v
    }

    #[test]
    fn program_clamps_and_maps() {
        let p = Program { layout: Layout::Surround51, first: 14 }.clamped();
        assert_eq!(p.first, 10);
        assert_eq!(p.map().len(), 6);
        assert_eq!(Program { layout: Layout::Stereo, first: 15 }.clamped().first, 14);
    }

    /// A -20 dBFS 997 Hz sine on L and R reads about -20 LUFS (BS.1770
    /// calibration: the K-weighting is ≈ +0.7 dB at 1 kHz, offset by -0.691).
    #[test]
    fn stereo_sine_loudness_and_correlation() {
        let (mon, mut rx) = subscribe(901);
        let amp = 10f64.powf(-20.0 / 20.0);
        let mut t = 0;
        // 3.2 s of audio.
        for _ in 0..700 {
            offer(901, 2, &sine_chunk(t, amp, &[0, 1, 2, 3], false));
            t += CHUNK as usize;
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut last = None;
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            match rx.try_recv() {
                Ok(f) => {
                    if f.signal {
                        last = Some(f)
                    }
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => {
                    if last.as_ref().is_some_and(|f| f.short_term.is_some()) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        let f = last.expect("frames");
        let m = f.momentary.expect("momentary");
        assert!((m - (-20.0)).abs() < 0.5, "momentary {m}");
        let i = f
            .integrated
            .unwrap_or_else(|| panic!("integrated: m {:?} s {:?} dur {} run {} drop {}", f.momentary, f.short_term, f.integrated_s, f.running, f.dropped));
        assert!((i - (-20.0)).abs() < 0.5, "integrated {i}");
        let sp = f.sample_peak[0].expect("peak");
        assert!((sp - (-20.0)).abs() < 0.2, "sample peak {sp}");
        let c = f.corr[0].expect("corr");
        assert!(c > 0.95, "corr {c}");
        assert!(f.sample_peak[5].is_none());
        let js = f.to_json(0, 1);
        let v: serde_json::Value = serde_json::from_str(&js).unwrap();
        assert_eq!(v["prog"]["layout"], "stereo");
        assert_eq!(v["g"].as_array().unwrap().len() % 2, 0);
        drop(rx);
        drop(mon);
    }

    #[test]
    fn inverted_pair_reads_negative_correlation() {
        let (_mon, mut rx) = subscribe(902);
        let amp = 0.25;
        let mut t = 0;
        for _ in 0..40 {
            offer(902, 2, &sine_chunk(t, amp, &[0, 1], true));
            t += CHUNK as usize;
            std::thread::sleep(Duration::from_millis(1));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut got = None;
        while Instant::now() < deadline && got.is_none() {
            if let Ok(f) = rx.try_recv() {
                if f.signal {
                    got = f.corr[0];
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(got.expect("corr") < -0.95);
    }
}
