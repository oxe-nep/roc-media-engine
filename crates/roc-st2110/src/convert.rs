//! The `converter` module (cross-converter): takes a stream from the bus
//! (`in:N` or `module:ID`) in whatever format it comes and publishes it in
//! one fixed format on its own stream (`module:ID`).
//!
//! Conversions work on the 2110-20 wire format (4:2:2, 8- or 10-bit pgroups)
//! in three steps, each only when needed:
//!
//! 1. Interlaced input becomes progressive frames at the field rate: each
//!    field fills its own lines and the others are interpolated between the
//!    field's lines above and below (`linear`), or copied from the nearest
//!    one (`double`).
//! 2. A different raster is scaled (4-tap Catmull-Rom, separable, luma and
//!    co-sited chroma each on their own grid), e.g. 720p50 to 1080p50.
//! 3. Interlaced output weaves two progressive frames: the first gives the
//!    top field (even lines), the second the bottom field.
//!
//! So 1080i50 → 1080p50 (step 1), 1080p50 → 1080i50 (step 3), 720p50 →
//! 1080p50 or 1080i50 (2, 2+3). The picture rate does not change: the
//! output's field (or frame) rate must be the input's. Audio passes through,
//! held back by the time the conversion adds to the picture.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::format::VideoFormat;
use crate::tap::StreamId;
use crate::tx::FrameRef;

/// Output formats offered (any the NMOS senders know is accepted).
pub const FORMATS: &[&str] = &["1080i50", "1080p50", "720p50", "1080i5994", "1080p5994", "720p5994"];
pub const DEINTERLACE: &[&str] = &["linear", "double"];

/// Threads a scaled frame is split over.
const SCALE_THREADS: usize = 4;

// ---------------------------------------------------------------------------
// Rows of components

/// One row of the wire format into components (Cb Y Cr Y …), 10-bit.
fn unpack_row(depth: u8, src: &[u8], out: &mut [u16]) {
    if depth == 8 {
        for (o, b) in out.iter_mut().zip(src) {
            *o = (*b as u16) << 2;
        }
        return;
    }
    for (o, g) in out.chunks_mut(4).zip(src.chunks_exact(5)) {
        let v = (g[0] as u64) << 32 | (g[1] as u64) << 24 | (g[2] as u64) << 16 | (g[3] as u64) << 8 | g[4] as u64;
        let c = [(v >> 30) as u16 & 0x3ff, (v >> 20) as u16 & 0x3ff, (v >> 10) as u16 & 0x3ff, v as u16 & 0x3ff];
        o.copy_from_slice(&c[..o.len()]);
    }
}

/// Components (10-bit) into one row of the wire format.
fn pack_row(depth: u8, comps: &[u16], dst: &mut [u8]) {
    if depth == 8 {
        for (d, c) in dst.iter_mut().zip(comps) {
            *d = ((*c + 2) >> 2).min(255) as u8;
        }
        return;
    }
    for (d, c) in dst.chunks_exact_mut(5).zip(comps.chunks(4)) {
        let mut q = [0u64; 4];
        for (q, c) in q.iter_mut().zip(c) {
            *q = (*c & 0x3ff) as u64;
        }
        let v = q[0] << 30 | q[1] << 20 | q[2] << 10 | q[3];
        d.copy_from_slice(&v.to_be_bytes()[3..]);
    }
}

fn comps_per_row(fmt: &VideoFormat) -> usize {
    fmt.width as usize * 2
}

/// The same raster as a progressive frame (an interlaced format's frame
/// rate becomes its field rate).
fn progressive(fmt: &VideoFormat) -> VideoFormat {
    let mut p = fmt.clone();
    if p.interlaced {
        p.interlaced = false;
        p.rate_num *= 2;
    }
    p
}

// ---------------------------------------------------------------------------
// Steps

/// Field `parity` (0: even lines, the top field) of `src` as a full frame
/// in `dst` (same raster). Bands of rows run on their own threads.
fn field_to_frame(fmt: &VideoFormat, src: &[u8], parity: usize, linear: bool, dst: &mut [u8]) {
    let (h, stride) = (fmt.height as usize, fmt.stride());
    let per = h.div_ceil(SCALE_THREADS).max(1);
    std::thread::scope(|s| {
        for (k, band) in dst[..h * stride].chunks_mut(per * stride).enumerate() {
            s.spawn(move || field_rows(fmt, src, parity, linear, k * per, band));
        }
    });
}

/// Rows `first..` of [`field_to_frame`] into `band`.
fn field_rows(fmt: &VideoFormat, src: &[u8], parity: usize, linear: bool, first: usize, band: &mut [u8]) {
    let (h, stride, n) = (fmt.height as usize, fmt.stride(), comps_per_row(fmt));
    let row = |y: usize| &src[y * stride..(y + 1) * stride];
    let (mut a, mut b) = (vec![0u16; n], vec![0u16; n]);
    for (r, d) in band.chunks_exact_mut(stride).enumerate() {
        let y = first + r;
        if y % 2 == parity {
            d.copy_from_slice(row(y));
            continue;
        }
        // The field's lines next to this one.
        let above = y.checked_sub(1);
        let below = (y + 1 < h).then_some(y + 1);
        match (above, below) {
            (Some(u), Some(l)) if linear => {
                unpack_row(fmt.depth, row(u), &mut a);
                unpack_row(fmt.depth, row(l), &mut b);
                for (x, y) in a.iter_mut().zip(&b) {
                    *x = (*x + *y + 1) >> 1;
                }
                pack_row(fmt.depth, &a, d);
            }
            (Some(u), _) => d.copy_from_slice(row(u)),
            (None, Some(l)) => d.copy_from_slice(row(l)),
            (None, None) => d.fill(0),
        }
    }
}

/// Two progressive frames into one interlaced frame: `top` gives the even
/// lines (first field), `bottom` the odd lines.
fn weave(fmt: &VideoFormat, top: &[u8], bottom: &[u8], dst: &mut [u8]) {
    let stride = fmt.stride();
    for (y, d) in dst.chunks_exact_mut(stride).take(fmt.height as usize).enumerate() {
        let s = if y % 2 == 0 { top } else { bottom };
        d.copy_from_slice(&s[y * stride..(y + 1) * stride]);
    }
}

/// Catmull-Rom weights for the 4 samples around a point `t` (0..1) past
/// the second, in 1/16384.
fn catmull_rom(t: f64) -> [i32; 4] {
    let (t2, t3) = (t * t, t * t * t);
    let w = [(-t3 + 2.0 * t2 - t) / 2.0, (3.0 * t3 - 5.0 * t2 + 2.0) / 2.0, (-3.0 * t3 + 4.0 * t2 + t) / 2.0, (t3 - t2) / 2.0];
    let mut q = w.map(|w| (w * 16384.0).round() as i32);
    // Exactly unity gain.
    q[1] += 16384 - q.iter().sum::<i32>();
    q
}

/// Per output sample: the 4 input samples and their weights.
struct Taps {
    idx: Vec<[usize; 4]>,
    w: Vec<[i32; 4]>,
}

impl Taps {
    /// `pos(i)`: where output sample `i` falls on the input grid.
    fn new(in_n: usize, out_n: usize, pos: impl Fn(usize) -> f64) -> Taps {
        let last = in_n.saturating_sub(1) as i64;
        let mut t = Taps { idx: Vec::with_capacity(out_n), w: Vec::with_capacity(out_n) };
        for i in 0..out_n {
            let x = pos(i);
            let x0 = x.floor();
            let f = x - x0;
            let x0 = x0 as i64;
            t.idx.push([-1, 0, 1, 2].map(|k| (x0 + k).clamp(0, last) as usize));
            t.w.push(catmull_rom(f));
        }
        t
    }

    fn apply(&self, i: usize, at: impl Fn(usize) -> i32) -> i32 {
        let (idx, w) = (&self.idx[i], &self.w[i]);
        (0..4).map(|k| w[k] * at(idx[k])).sum::<i32>()
    }
}

/// Scales progressive frames from one raster to another (and depth).
struct Scaler {
    from: VideoFormat,
    to: VideoFormat,
    luma: Taps,
    chroma: Taps,
    rows: Taps,
    /// Rows scaled across, components ×16384 → ×1 (rounded), not clamped.
    mid: Vec<i32>,
}

impl Scaler {
    fn new(from: &VideoFormat, to: &VideoFormat) -> Scaler {
        let (iw, ow) = (from.width as usize, to.width as usize);
        let (ih, oh) = (from.height as usize, to.height as usize);
        let sx = iw as f64 / ow as f64;
        let sy = ih as f64 / oh as f64;
        // Centres line up; chroma sits on the even luma samples (co-sited).
        let luma = Taps::new(iw, ow, |i| (i as f64 + 0.5) * sx - 0.5);
        // Chroma sample j sits on luma sample 2j: map that on the luma grid,
        // then halve onto the input's chroma grid.
        let chroma = Taps::new(iw / 2, ow / 2, |j| (((2 * j) as f64 + 0.5) * sx - 0.5) / 2.0);
        let rows = Taps::new(ih, oh, |y| (y as f64 + 0.5) * sy - 0.5);
        Scaler { from: from.clone(), to: to.clone(), luma, chroma, rows, mid: vec![0; ih * ow * 2] }
    }

    fn run(&mut self, src: &[u8], dst: &mut [u8]) {
        let (from, to) = (&self.from, &self.to);
        let (ih, ow) = (from.height as usize, to.width as usize);
        let (ss, ds) = (from.stride(), to.stride());
        let (n_in, n_out) = (comps_per_row(from), ow * 2);
        let (luma, chroma, rows) = (&self.luma, &self.chroma, &self.rows);
        // Across: each input row to the output width.
        let per = ih.div_ceil(SCALE_THREADS).max(1);
        std::thread::scope(|s| {
            for (k, mid) in self.mid.chunks_mut(per * n_out).enumerate() {
                s.spawn(move || {
                    let mut c = vec![0u16; n_in];
                    for (r, out) in mid.chunks_exact_mut(n_out).enumerate() {
                        let y = k * per + r;
                        unpack_row(from.depth, &src[y * ss..(y + 1) * ss], &mut c);
                        for x in 0..ow {
                            out[2 * x + 1] = (luma.apply(x, |i| c[2 * i + 1] as i32) + 8192) >> 14;
                        }
                        for j in 0..ow / 2 {
                            out[4 * j] = (chroma.apply(j, |i| c[4 * i] as i32) + 8192) >> 14;
                            out[4 * j + 2] = (chroma.apply(j, |i| c[4 * i + 2] as i32) + 8192) >> 14;
                        }
                    }
                });
            }
        });
        // Down: each output row from the scaled rows.
        let mid = &self.mid;
        let oh = to.height as usize;
        let per = oh.div_ceil(SCALE_THREADS).max(1);
        std::thread::scope(|s| {
            for (k, out) in dst[..oh * ds].chunks_mut(per * ds).enumerate() {
                s.spawn(move || {
                    let mut c = vec![0u16; n_out];
                    for (r, d) in out.chunks_exact_mut(ds).enumerate() {
                        let y = k * per + r;
                        for (x, v) in c.iter_mut().enumerate() {
                            let acc = rows.apply(y, |i| mid[i * n_out + x]);
                            *v = ((acc + 8192) >> 14).clamp(4, 1019) as u16;
                        }
                        pack_row(to.depth, &c, d);
                    }
                });
            }
        });
    }
}

// ---------------------------------------------------------------------------
// The plan for one input format

struct Plan {
    input: VideoFormat,
    output: VideoFormat,
    /// Same format: frames pass as they are.
    passthrough: bool,
    /// Interlaced input to progressive frames (linear interpolation?).
    deinterlace: Option<bool>,
    scaler: Option<Scaler>,
    /// Progressive in the output's raster and depth, before weaving.
    mid: VideoFormat,
    /// First frame of a pair to weave.
    pending: Option<Vec<u8>>,
    pool: crate::pool::FramePool,
}

/// Picture rate as a fraction, for comparing.
fn same_rate(a: (u32, u32), b: (u32, u32)) -> bool {
    a.0 as u64 * b.1 as u64 == b.0 as u64 * a.1 as u64
}

impl Plan {
    fn new(input: &VideoFormat, output: &VideoFormat, linear: bool) -> Result<Plan, String> {
        let pin = progressive(input);
        let pout = progressive(output);
        if !same_rate((pin.rate_num, pin.rate_den), (pout.rate_num, pout.rate_den)) {
            return Err(format!(
                "{} → {}: the picture rate would change (only scan and size are converted)",
                input.describe(),
                output.describe()
            ));
        }
        if input.width % 2 != 0 || output.width % 2 != 0 || output.height % 2 != 0 {
            return Err("odd widths or heights are not supported".into());
        }
        let passthrough = input.same_raster(output);
        let resize = (input.width, input.height) != (output.width, output.height);
        let mut mid = pout.clone();
        mid.depth = output.depth;
        let scaler = (resize || input.depth != output.depth).then(|| Scaler::new(&pin, &mid));
        let pool = crate::pool::FramePool::new(output.frame_bytes());
        pool.prefill(4);
        Ok(Plan {
            input: input.clone(),
            output: output.clone(),
            passthrough,
            deinterlace: (input.interlaced && !passthrough).then_some(linear),
            scaler,
            mid,
            pending: None,
            pool,
        })
    }

    fn describe(&self) -> String {
        if self.passthrough {
            return "pass-through".into();
        }
        let mut steps = Vec::new();
        if let Some(l) = self.deinterlace {
            steps.push(format!("de-interlace ({})", if l { "linear" } else { "line doubling" }));
        }
        if let Some(s) = &self.scaler {
            if (s.from.width, s.from.height) != (s.to.width, s.to.height) {
                steps.push(format!("scale {}×{} → {}×{}", s.from.width, s.from.height, s.to.width, s.to.height));
            }
            if s.from.depth != s.to.depth {
                steps.push(format!("{}-bit → {}-bit", s.from.depth, s.to.depth));
            }
        }
        if self.output.interlaced {
            steps.push("interlace".into());
        }
        steps.join(", ")
    }

    /// How much later the picture leaves than it would unconverted, roughly:
    /// weaving waits for the second frame of each pair.
    fn latency(&self) -> Duration {
        if self.output.interlaced && !self.passthrough && !self.input.interlaced {
            Duration::from_nanos(1_000_000_000 * self.mid.rate_den as u64 / self.mid.rate_num.max(1) as u64)
        } else {
            Duration::ZERO
        }
    }

    /// Convert one input frame: none, one or two output frames.
    fn run(&mut self, frame: &FrameRef) -> Vec<FrameRef> {
        if self.passthrough {
            return vec![frame.clone()];
        }
        let src = (**frame).as_ref();
        if src.len() < self.input.frame_bytes() {
            return Vec::new();
        }
        let pin = progressive(&self.input);
        // De-interlace only: straight into the output frames.
        if let (Some(linear), None, false) = (self.deinterlace, &self.scaler, self.output.interlaced) {
            return (0..2)
                .map(|p| {
                    let mut o = self.pool.get();
                    field_to_frame(&pin, src, p, linear, o.as_mut());
                    Arc::new(o) as FrameRef
                })
                .collect();
        }
        // 1. Progressive frames in the input's raster.
        let progs: Vec<std::borrow::Cow<[u8]>> = match self.deinterlace {
            Some(linear) => (0..2)
                .map(|p| {
                    let mut b = vec![0u8; pin.frame_bytes()];
                    field_to_frame(&pin, src, p, linear, &mut b);
                    std::borrow::Cow::Owned(b)
                })
                .collect(),
            None => vec![std::borrow::Cow::Borrowed(src)],
        };
        let mut out = Vec::new();
        for p in progs {
            // 2. In the output's raster and depth.
            let frame: Vec<u8> = match &mut self.scaler {
                Some(s) => {
                    let mut b = vec![0u8; self.mid.frame_bytes()];
                    s.run(&p, &mut b);
                    b
                }
                None => p.into_owned(),
            };
            // 3. Woven, or as it is.
            if self.output.interlaced {
                match self.pending.take() {
                    None => self.pending = Some(frame),
                    Some(top) => {
                        let mut o = self.pool.get();
                        weave(&self.output, &top, &frame, o.as_mut());
                        out.push(Arc::new(o) as FrameRef);
                    }
                }
            } else {
                let mut o = self.pool.get();
                o.as_mut()[..frame.len()].copy_from_slice(&frame);
                out.push(Arc::new(o) as FrameRef);
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// The module

struct Settings {
    source: StreamId,
    output: VideoFormat,
    linear: bool,
    audio_delay_ms: Option<u32>,
}

fn format_of(name: &str, depth: u8) -> Option<VideoFormat> {
    let m = roc_nmos::senders::VideoMode::parse(name)?;
    Some(VideoFormat {
        width: m.width,
        height: m.height,
        rate_num: m.rate_num,
        rate_den: m.rate_den,
        interlaced: m.interlaced,
        depth,
        colorimetry: "BT709".into(),
        tcs: "SDR".into(),
    })
}

fn settings(config: &Value) -> Result<Settings, String> {
    let src = config["source"].as_str().ok_or("`source` is required: `in:N` or `module:ID`")?;
    let source = StreamId::parse(src).ok_or_else(|| format!("`source` must be `in:N` or `module:ID`, not `{src}`"))?;
    let depth = match config["depth"].as_u64() {
        None | Some(10) => 10,
        Some(8) => 8,
        Some(d) => return Err(format!("`depth` must be 8 or 10, not {d}")),
    };
    let name = config["format"].as_str().ok_or("`format` is required, e.g. `1080p50`")?;
    let output = format_of(name, depth).ok_or_else(|| format!("unknown format `{name}` (try {})", FORMATS.join(", ")))?;
    let linear = match config["deinterlace"].as_str() {
        None | Some("linear") => true,
        Some("double") => false,
        Some(o) => return Err(format!("`deinterlace` must be {}, not `{o}`", DEINTERLACE.join(" or "))),
    };
    let audio_delay_ms = match &config["audio_delay_ms"] {
        Value::Null => None,
        v => Some(v.as_u64().filter(|d| *d <= 1000).ok_or("`audio_delay_ms` must be 0–1000")? as u32),
    };
    Ok(Settings { source, output, linear, audio_delay_ms })
}

#[derive(Default)]
struct Stats {
    state: String,
    input_format: Option<String>,
    plan: Option<String>,
    frames_in: u64,
    frames_out: u64,
    audio_chunks: u64,
    /// Time to convert a frame (ms, smoothed).
    convert_ms: f64,
    last_error: Option<String>,
}

pub struct Converter {
    source: StreamId,
    stream: StreamId,
    output: VideoFormat,
    stats: Arc<Mutex<Stats>>,
    audio_delay_ms: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Converter {
    /// Config: `{"source": "in:N" | "module:ID", "format": "1080p50", "depth":
    /// 10, "deinterlace": "linear" | "double", "audio_delay_ms": auto}`.
    pub fn check(config: &Value) -> Result<(), String> {
        settings(config).map(|_| ())
    }

    pub fn start(id: &str, config: &Value) -> Result<Converter, String> {
        let s = settings(config)?;
        let stream = StreamId::Module(id.to_string());
        if s.source == stream {
            return Err("a converter cannot take its own output".into());
        }
        crate::tap::declare_format(&stream, &s.output);
        let stats = Arc::new(Mutex::new(Stats { state: "waiting for the source".into(), ..Default::default() }));
        let stop = Arc::new(AtomicBool::new(false));
        let delay = Arc::new(AtomicU64::new(s.audio_delay_ms.unwrap_or(0) as u64));
        let mut c = Converter {
            source: s.source.clone(),
            stream: stream.clone(),
            output: s.output.clone(),
            stats: stats.clone(),
            audio_delay_ms: delay.clone(),
            stop: stop.clone(),
            threads: Vec::new(),
        };
        let (st, sp, dl, src, out, fixed) = (stats.clone(), stop.clone(), delay.clone(), s.source.clone(), stream.clone(), s.audio_delay_ms.is_some());
        let (fmt, linear) = (s.output.clone(), s.linear);
        c.threads.push(
            std::thread::Builder::new()
                .name(format!("conv-{id}"))
                .spawn(move || video(src, out, fmt, linear, &st, &sp, (!fixed).then_some(&*dl)))
                .map_err(|e| e.to_string())?,
        );
        let (st, src, out) = (stats, s.source, stream);
        c.threads.push(
            std::thread::Builder::new()
                .name(format!("conv-a-{id}"))
                .spawn(move || audio(src, out, &st, &stop, &delay))
                .map_err(|e| e.to_string())?,
        );
        Ok(c)
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl crate::module::Module for Converter {
    fn status(&self) -> Value {
        let s = self.stats.lock();
        json!({
            "state": s.state,
            "source": self.source.to_string(),
            "input_format": s.input_format,
            "video_format": self.output.describe(),
            "plan": s.plan,
            "frames_in": s.frames_in,
            "frames": s.frames_out,
            "audio_chunks": s.audio_chunks,
            "audio_delay_ms": self.audio_delay_ms.load(Ordering::Relaxed),
            "convert_ms": (s.convert_ms * 10.0).round() / 10.0,
            "last_error": s.last_error,
            "stream": self.stream.to_string(),
        })
    }
}

fn video(source: StreamId, out: StreamId, output: VideoFormat, linear: bool, stats: &Mutex<Stats>, stop: &AtomicBool, auto_delay: Option<&AtomicU64>) {
    crate::recorder::run_off_reserved_cpus();
    let (rx, _tap) = crate::tap::subscribe_video_any(source, 4);
    let mut plan: Option<Result<Plan, String>> = None;
    while !stop.load(Ordering::Relaxed) {
        let (fmt, frame) = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(f) => f,
            Err(RecvTimeoutError::Timeout) => {
                let mut s = stats.lock();
                if s.frames_in > 0 && s.state == "running" {
                    s.state = "waiting for the source".into();
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if plan.as_ref().is_none_or(|p| match p {
            Ok(p) => !p.input.same_raster(&fmt),
            Err(_) => stats.lock().input_format.as_deref() != Some(fmt.describe().as_str()),
        }) {
            let p = Plan::new(&fmt, &output, linear);
            let mut s = stats.lock();
            s.input_format = Some(fmt.describe());
            match &p {
                Ok(p) => {
                    tracing::info!(stream = %out, input = %fmt.describe(), output = %output.describe(), plan = %p.describe(), "converter");
                    s.plan = Some(p.describe());
                    s.last_error = None;
                    if let Some(d) = auto_delay {
                        d.store(p.latency().as_millis() as u64, Ordering::Relaxed);
                    }
                }
                Err(e) => {
                    tracing::warn!(stream = %out, error = %e, "converter");
                    s.plan = None;
                    s.state = "error".into();
                    s.last_error = Some(e.clone());
                }
            }
            plan = Some(p);
        }
        let Some(Ok(p)) = plan.as_mut() else { continue };
        let t = Instant::now();
        let frames = p.run(&frame);
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        {
            let mut s = stats.lock();
            s.state = "running".into();
            s.frames_in += 1;
            s.frames_out += frames.len() as u64;
            s.convert_ms = if s.frames_in == 1 { ms } else { s.convert_ms * 0.95 + ms * 0.05 };
        }
        for f in frames {
            crate::tap::publish_video(&out, &output, f);
        }
    }
}

fn audio(source: StreamId, out: StreamId, stats: &Mutex<Stats>, stop: &AtomicBool, delay_ms: &AtomicU64) {
    crate::recorder::run_off_reserved_cpus();
    let (rx, _tap) = crate::tap::subscribe_audio_raw(source, 512);
    let mut held: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
    while !stop.load(Ordering::Relaxed) {
        let delay = Duration::from_millis(delay_ms.load(Ordering::Relaxed));
        let now = Instant::now();
        while held.front().is_some_and(|(t, _)| *t + delay <= now) {
            let (_, c) = held.pop_front().expect("checked");
            crate::tap::publish_audio(&out, &c);
            stats.lock().audio_chunks += 1;
        }
        let wait = held.front().map_or(Duration::from_millis(50), |(t, _)| (*t + delay).saturating_duration_since(now)).min(Duration::from_millis(50));
        match rx.recv_timeout(wait) {
            Ok(c) => held.push_back((Instant::now(), c)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(name: &str, depth: u8) -> VideoFormat {
        format_of(name, depth).unwrap()
    }

    /// A frame whose components are `f(row, component index)`.
    fn frame(fmt: &VideoFormat, f: impl Fn(usize, usize) -> u16) -> Vec<u8> {
        let mut b = vec![0u8; fmt.frame_bytes()];
        let n = comps_per_row(fmt);
        for y in 0..fmt.height as usize {
            let c: Vec<u16> = (0..n).map(|i| f(y, i)).collect();
            pack_row(fmt.depth, &c, &mut b[y * fmt.stride()..(y + 1) * fmt.stride()]);
        }
        b
    }

    fn comps(fmt: &VideoFormat, b: &[u8], y: usize) -> Vec<u16> {
        let mut c = vec![0u16; comps_per_row(fmt)];
        unpack_row(fmt.depth, &b[y * fmt.stride()..(y + 1) * fmt.stride()], &mut c);
        c
    }

    #[test]
    fn rows_pack_and_unpack() {
        for depth in [8, 10] {
            let f = VideoFormat { width: 12, height: 1, ..fmt("1080p50", depth) };
            let src: Vec<u16> = (0..24).map(|i| (64 + i * 36) as u16 & !if depth == 8 { 3 } else { 0 }).collect();
            let mut b = vec![0u8; f.stride()];
            pack_row(depth, &src, &mut b);
            let mut back = vec![0u16; 24];
            unpack_row(depth, &b, &mut back);
            assert_eq!(back, src, "depth {depth}");
        }
    }

    #[test]
    fn deinterlace_keeps_the_field_and_interpolates() {
        let f = VideoFormat { width: 8, height: 6, ..fmt("1080p50", 10) };
        // Each row's value is 100 × row: field lines exact, others in between.
        let src = frame(&f, |y, _| 100 + 100 * y as u16);
        let mut top = vec![0u8; f.frame_bytes()];
        field_to_frame(&f, &src, 0, true, &mut top);
        assert_eq!(comps(&f, &top, 0)[0], 100);
        assert_eq!(comps(&f, &top, 1)[0], 200, "between rows 0 and 2");
        assert_eq!(comps(&f, &top, 2)[0], 300);
        assert_eq!(comps(&f, &top, 5)[0], 500, "last line copies the one above");
        let mut bottom = vec![0u8; f.frame_bytes()];
        field_to_frame(&f, &src, 1, false, &mut bottom);
        assert_eq!(comps(&f, &bottom, 0)[0], 200, "first line copies the one below");
        assert_eq!(comps(&f, &bottom, 2)[0], 200, "doubling copies the line above");
        assert_eq!(comps(&f, &bottom, 3)[0], 400);
    }

    #[test]
    fn weave_takes_even_lines_from_the_first() {
        let f = VideoFormat { width: 8, height: 4, ..fmt("1080i50", 10) };
        let a = frame(&f, |_, _| 100);
        let b = frame(&f, |_, _| 900);
        let mut o = vec![0u8; f.frame_bytes()];
        weave(&f, &a, &b, &mut o);
        let rows: Vec<u16> = (0..4).map(|y| comps(&f, &o, y)[1]).collect();
        assert_eq!(rows, [100, 900, 100, 900]);
    }

    #[test]
    fn scaling_keeps_flat_areas_and_ramps() {
        let from = VideoFormat { width: 16, height: 8, ..fmt("720p50", 10) };
        let to = VideoFormat { width: 24, height: 12, ..fmt("1080p50", 10) };
        // Flat: unchanged.
        let flat = frame(&from, |_, i| if i % 2 == 1 { 500 } else { 512 });
        let mut s = Scaler::new(&from, &to);
        let mut o = vec![0u8; to.frame_bytes()];
        s.run(&flat, &mut o);
        for y in 0..12 {
            let c = comps(&to, &o, y);
            assert!(c.iter().enumerate().all(|(i, v)| *v == if i % 2 == 1 { 500 } else { 512 }), "row {y}: {c:?}");
        }
        // A vertical ramp stays monotonic and in range.
        let ramp = frame(&from, |y, _| 100 + 100 * y as u16);
        s.run(&ramp, &mut o);
        let col: Vec<u16> = (0..12).map(|y| comps(&to, &o, y)[1]).collect();
        assert!(col.windows(2).all(|w| w[1] >= w[0]), "{col:?}");
        // Catmull-Rom overshoots a little where the ramp meets the edge.
        assert!(col[0] >= 90 && col[11] <= 810, "{col:?}");
    }

    #[test]
    fn plans() {
        let p = Plan::new(&fmt("1080i50", 10), &fmt("1080p50", 10), true).unwrap();
        assert_eq!(p.describe(), "de-interlace (linear)");
        let p = Plan::new(&fmt("1080p50", 10), &fmt("1080i50", 10), true).unwrap();
        assert_eq!(p.describe(), "interlace");
        assert_eq!(p.latency(), Duration::from_millis(20));
        let p = Plan::new(&fmt("720p50", 10), &fmt("1080p50", 10), true).unwrap();
        assert_eq!(p.describe(), "scale 1280×720 → 1920×1080");
        let p = Plan::new(&fmt("720p50", 10), &fmt("1080i50", 10), true).unwrap();
        assert_eq!(p.describe(), "scale 1280×720 → 1920×1080, interlace");
        assert!(Plan::new(&fmt("1080p50", 10), &fmt("1080p50", 10), true).unwrap().passthrough);
        assert!(Plan::new(&fmt("1080p5994", 10), &fmt("1080p50", 10), true).is_err());
        assert!(Plan::new(&fmt("1080p25", 10), &fmt("1080i50", 10), true).is_err());
    }

    #[test]
    fn frames_out_per_frame_in() {
        // Small rasters, same shapes as the real conversions.
        let i = VideoFormat { width: 8, height: 4, ..fmt("1080i50", 10) };
        let p = VideoFormat { width: 8, height: 4, ..fmt("1080p50", 10) };
        let fr = |f: &VideoFormat| Arc::new(vec![0u8; f.frame_bytes()]) as FrameRef;
        let mut deint = Plan::new(&i, &p, true).unwrap();
        assert_eq!(deint.run(&fr(&i)).len(), 2);
        let mut inter = Plan::new(&p, &i, true).unwrap();
        assert_eq!(inter.run(&fr(&p)).len(), 0);
        assert_eq!(inter.run(&fr(&p)).len(), 1);
    }

    /// Per-frame cost at full size: `cargo test --release -- --ignored timings --nocapture`.
    #[test]
    #[ignore]
    fn timings() {
        for (a, b) in [("1080i50", "1080p50"), ("1080p50", "1080i50"), ("720p50", "1080p50"), ("720p50", "1080i50")] {
            let (i, o) = (fmt(a, 10), fmt(b, 10));
            let mut p = Plan::new(&i, &o, true).unwrap();
            let f = Arc::new(frame(&i, |y, x| (64 + (y * 7 + x * 3) % 900) as u16)) as FrameRef;
            let t = Instant::now();
            let n = 50;
            let mut out = 0;
            for _ in 0..n {
                out += p.run(&f).len();
            }
            println!("{a} → {b}: {:.2} ms per input frame ({out} out)", t.elapsed().as_secs_f64() * 1000.0 / n as f64);
        }
    }

    #[test]
    fn settings_are_checked() {
        let s = settings(&json!({ "source": "in:3", "format": "1080p50" })).unwrap();
        assert_eq!(s.source, StreamId::Input(3));
        assert!(s.linear && s.audio_delay_ms.is_none() && s.output.depth == 10);
        assert!(settings(&json!({ "source": "module:ts1", "format": "1080i50", "deinterlace": "double", "audio_delay_ms": 40 })).is_ok());
        for bad in [
            json!({ "format": "1080p50" }),
            json!({ "source": "out:1", "format": "1080p50" }),
            json!({ "source": "in:1", "format": "4k" }),
            json!({ "source": "in:1", "format": "1080p50", "deinterlace": "yadif" }),
            json!({ "source": "in:1", "format": "1080p50", "audio_delay_ms": 5000 }),
        ] {
            assert!(settings(&bad).is_err(), "{bad}");
        }
    }
}
