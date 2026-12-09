//! Video scopes for shading: waveform (luma, YCbCr parade or RGB parade) and
//! vectorscope of one input, on demand.
//!
//! The receive worker offers each assembled frame by reference (no copy);
//! while someone watches the input, the scope thread analyses every frame
//! (about 270 lines of it, all pixels), and publishes the traces as hit
//! levels (0–15, two per byte, deflated) plus a few levels for the readout.
//! The viewer colours and draws the traces and the graticule itself.
//!
//! Trace message: width u16 LE, height u16 LE, then zlib of the packed
//! levels, row by row (high nibble = left pixel).
//!
//! Waveform rows are 10-bit code values / 4 (row 0 = code 1023 at the top);
//! RGB is BT.709 limited range scaled like luma (64 = 0 %, 940 = 100 %).
//! The parade panels never overlap: the viewer colours each third itself.
//! Vectorscope: x = Cb, y = Cr (up), 10-bit code / 4.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::format::VideoFormat;
use crate::tx::FrameRef;

/// Waveform columns / rows, vectorscope size.
pub const WFM_W: usize = 768;
pub const WFM_H: usize = 256;
pub const VEC: usize = 256;
/// Every frame (full frame rate); a frame that arrives while the previous
/// one is still being analysed is skipped.
const INTERVAL: Duration = Duration::ZERO;
const IDLE_STOP: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WfmMode {
    #[serde(rename = "luma")]
    Luma,
    #[serde(rename = "ycbcr")]
    YCbCr,
    #[serde(rename = "rgb")]
    Rgb,
}

struct Offered {
    fmt: VideoFormat,
    frame: FrameRef,
}

static FEEDS: LazyLock<Mutex<HashMap<u32, SyncSender<Offered>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static ANY: AtomicBool = AtomicBool::new(false);
static SCOPES: LazyLock<Mutex<HashMap<u32, Arc<Scope>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static VIEWER_ID: AtomicU64 = AtomicU64::new(1);

/// Does anyone watch `device`'s scopes? (Checked per frame on the receive worker.)
pub fn wants(device: u32) -> bool {
    ANY.load(Ordering::Relaxed) && FEEDS.lock().contains_key(&device)
}

/// From a receive worker: the newest frame of `device`. Dropped when the
/// scope thread is busy, so it never holds more than one receive buffer.
pub fn offer(device: u32, fmt: &VideoFormat, frame: &FrameRef) {
    if !ANY.load(Ordering::Relaxed) {
        return;
    }
    if let Some(tx) = FEEDS.lock().get(&device) {
        let _ = tx.try_send(Offered { fmt: fmt.clone(), frame: frame.clone() });
    }
}

/// Levels of the analysed frame, for the readout.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Levels {
    /// Luma min / max, % (0 % = code 64, 100 % = 940).
    pub y_min: f32,
    pub y_max: f32,
    /// Share of pixels above 100 % luma (super-white) / below 0 % (super-black), %.
    pub y_over: f32,
    pub y_under: f32,
    /// Share of pixels whose R, G or B is outside 0–100 % (more than ±1 %), %.
    pub rgb_out: f32,
}

pub struct ScopeFrame {
    pub format: String,
    pub levels: Levels,
    pub wfm: HashMap<WfmMode, Arc<Vec<u8>>>,
    pub vector: Arc<Vec<u8>>,
}

/// One watched input.
pub struct Scope {
    device: u32,
    tx: broadcast::Sender<Arc<ScopeFrame>>,
    /// Waveform mode per viewer; the thread renders the union.
    modes: Mutex<HashMap<u64, WfmMode>>,
}

/// A viewer: its frames, and its waveform mode. Dropping it leaves.
pub struct Viewer {
    scope: Arc<Scope>,
    id: u64,
    pub rx: broadcast::Receiver<Arc<ScopeFrame>>,
}

impl Viewer {
    pub fn set_mode(&self, m: WfmMode) {
        self.scope.modes.lock().insert(self.id, m);
    }

    pub fn mode(&self) -> WfmMode {
        self.scope.modes.lock().get(&self.id).copied().unwrap_or(WfmMode::Luma)
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.scope.modes.lock().remove(&self.id);
    }
}

/// Watch `device`'s scopes.
pub fn subscribe(device: u32, mode: WfmMode) -> Viewer {
    let id = VIEWER_ID.fetch_add(1, Ordering::Relaxed);
    let mut scopes = SCOPES.lock();
    let scope = match scopes.get(&device) {
        Some(s) => s.clone(),
        None => {
            let (tx, _) = broadcast::channel(4);
            let s = Arc::new(Scope { device, tx, modes: Mutex::new(HashMap::new()) });
            scopes.insert(device, s.clone());
            let (ftx, frx) = sync_channel(1);
            FEEDS.lock().insert(device, ftx);
            ANY.store(true, Ordering::Relaxed);
            let t = s.clone();
            if let Err(e) = std::thread::Builder::new().name(format!("scope-{device}")).spawn(move || run(t, frx)) {
                tracing::error!(device, error = %e, "scope: thread spawn failed");
            }
            s
        }
    };
    scope.modes.lock().insert(id, mode);
    let rx = scope.tx.subscribe();
    Viewer { scope, id, rx }
}

fn run(scope: Arc<Scope>, rx: Receiver<Offered>) {
    let device = scope.device;
    tracing::info!(device, "scope started");
    let mut acc = Accum::new();
    let mut next = Instant::now();
    let mut idle_since: Option<Instant> = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(o) => {
                if Instant::now() >= next {
                    next = Instant::now() + INTERVAL;
                    let modes: Vec<WfmMode> = {
                        let m = scope.modes.lock();
                        let mut v: Vec<WfmMode> = m.values().copied().collect();
                        v.sort_by_key(|m| *m as u8);
                        v.dedup();
                        v
                    };
                    let levels = acc.analyse(&o.fmt, (*o.frame).as_ref(), &modes);
                    let format = o.fmt.describe();
                    // Back to the receive pool before encoding.
                    drop(o);
                    let frame = acc.render(&modes, levels, format);
                    let _ = scope.tx.send(Arc::new(frame));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if scope.tx.receiver_count() == 0 {
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= IDLE_STOP {
                let mut scopes = SCOPES.lock();
                if scope.tx.receiver_count() == 0 {
                    if scopes.get(&device).is_some_and(|s| Arc::ptr_eq(s, &scope)) {
                        scopes.remove(&device);
                    }
                    break;
                }
            }
        } else {
            idle_since = None;
        }
    }
    let mut feeds = FEEDS.lock();
    feeds.remove(&device);
    ANY.store(!feeds.is_empty(), Ordering::Relaxed);
    tracing::info!(device, "scope stopped");
}

/// Hit counts, reused between frames.
struct Accum {
    luma: Vec<u32>,
    parade: Vec<u32>,
    /// RGB parade: one map, R / G / B in the left / middle / right third.
    rgb: Vec<u32>,
    vec: Vec<u32>,
}

#[inline]
fn read_pg(p: &[u8], depth: u8) -> [u16; 4] {
    if depth == 8 {
        [(p[0] as u16) << 2, (p[1] as u16) << 2, (p[2] as u16) << 2, (p[3] as u16) << 2]
    } else {
        let v = ((p[0] as u64) << 32) | ((p[1] as u64) << 24) | ((p[2] as u64) << 16) | ((p[3] as u64) << 8) | p[4] as u64;
        [(v >> 30) as u16 & 0x3ff, (v >> 20) as u16 & 0x3ff, (v >> 10) as u16 & 0x3ff, v as u16 & 0x3ff]
    }
}

/// Waveform row of a 10-bit code (row 0 at the top).
#[inline]
fn row(code: i32) -> usize {
    (WFM_H - 1) - (code.clamp(0, 1023) as usize >> 2)
}

impl Accum {
    fn new() -> Self {
        Accum {
            luma: vec![0; WFM_W * WFM_H],
            parade: vec![0; WFM_W * WFM_H],
            rgb: vec![0; WFM_W * WFM_H],
            vec: vec![0; VEC * VEC],
        }
    }

    /// Count every pixel of about 270 lines (every 4th line of 1080).
    fn analyse(&mut self, fmt: &VideoFormat, data: &[u8], modes: &[WfmMode]) -> Levels {
        self.luma.iter_mut().for_each(|c| *c = 0);
        self.parade.iter_mut().for_each(|c| *c = 0);
        self.rgb.iter_mut().for_each(|c| *c = 0);
        self.vec.iter_mut().for_each(|c| *c = 0);
        let want_luma = modes.contains(&WfmMode::Luma);
        let want_parade = modes.contains(&WfmMode::YCbCr);
        let want_rgb = modes.contains(&WfmMode::Rgb);

        let (pg_bytes, _) = fmt.pgroup();
        let w = fmt.width as usize;
        let pgs = w / 2;
        let stride = fmt.stride();
        let h = fmt.height as usize;
        let step = (h / 270).max(1);
        let third = WFM_W / 3;
        // Column per pgroup (both pixels of a pgroup share the chroma column).
        let col_full: Vec<usize> = (0..pgs).map(|i| i * WFM_W / pgs).collect();
        let col_third: Vec<usize> = (0..pgs).map(|i| i * third / pgs).collect();

        let (mut y_min, mut y_max) = (1023u16, 0u16);
        let (mut over, mut under, mut out, mut n) = (0u64, 0u64, 0u64, 0u64);
        let mut line = 0;
        while line < h {
            let off = line * stride;
            let Some(row_bytes) = data.get(off..off + pgs * pg_bytes) else { break };
            for (i, pg) in row_bytes.chunks_exact(pg_bytes).enumerate() {
                let [cb, y0, cr, y1] = read_pg(pg, fmt.depth);
                let cf = col_full[i];
                for y in [y0, y1] {
                    y_min = y_min.min(y);
                    y_max = y_max.max(y);
                    over += (y > 940) as u64;
                    under += (y < 64) as u64;
                    if want_luma {
                        self.luma[row(y as i32) * WFM_W + cf] += 1;
                    }
                }
                n += 2;
                if want_parade {
                    let c = col_third[i];
                    self.parade[row(y0 as i32) * WFM_W + c] += 1;
                    self.parade[row(y1 as i32) * WFM_W + c] += 1;
                    self.parade[row(cb as i32) * WFM_W + third + c] += 1;
                    self.parade[row(cr as i32) * WFM_W + 2 * third + c] += 1;
                }
                // Vectorscope: chroma per pgroup.
                self.vec[(VEC - 1 - (cr as usize >> 2)) * VEC + (cb as usize >> 2)] += 1;
                // BT.709 limited-range YCbCr → R'G'B' in codes on the luma scale.
                let pb = (cb as f32 - 512.0) / 896.0;
                let pr = (cr as f32 - 512.0) / 896.0;
                let dr = 1.5748 * pr;
                let dg = -0.1873 * pb - 0.4681 * pr;
                let db = 1.8556 * pb;
                for y in [y0, y1] {
                    let yn = (y as f32 - 64.0) / 876.0;
                    let rgb = [yn + dr, yn + dg, yn + db];
                    if rgb.iter().any(|v| *v < -0.01 || *v > 1.01) {
                        out += 1;
                    }
                    if want_rgb {
                        for (k, v) in rgb.iter().enumerate() {
                            let code = (64.0 + v * 876.0) as i32;
                            self.rgb[row(code) * WFM_W + k * third + col_third[i]] += 1;
                        }
                    }
                }
            }
            line += step;
        }
        let pct = |c: u16| (c as f32 - 64.0) / 876.0 * 100.0;
        let share = |c: u64| if n == 0 { 0.0 } else { c as f32 * 100.0 / n as f32 };
        Levels {
            y_min: pct(y_min),
            y_max: pct(y_max),
            y_over: share(over),
            y_under: share(under),
            rgb_out: share(out),
        }
    }

    fn render(&self, modes: &[WfmMode], levels: Levels, format: String) -> ScopeFrame {
        let mut wfm = HashMap::new();
        for m in modes {
            let t = match m {
                WfmMode::Luma => trace(&self.luma, WFM_W, WFM_H),
                WfmMode::YCbCr => trace(&self.parade, WFM_W, WFM_H),
                WfmMode::Rgb => trace(&self.rgb, WFM_W, WFM_H),
            };
            wfm.insert(*m, Arc::new(t));
        }
        ScopeFrame { format, levels, wfm, vector: Arc::new(trace(&self.vec, VEC, VEC)) }
    }
}

/// Hits → level 0–15 (log): 1 hit = 4, 3 = 8, 7 = 12, 15+ = 15.
#[inline]
fn level(c: u32) -> u8 {
    if c == 0 {
        0
    } else {
        ((4.0 * (1.0 + c as f32).log2()).round() as u32).min(15) as u8
    }
}

/// A trace for the wire: w, h (u16 LE), then zlib of the packed levels.
fn trace(counts: &[u32], w: usize, h: usize) -> Vec<u8> {
    use std::io::Write;
    let packed: Vec<u8> = counts.chunks_exact(2).map(|p| (level(p[0]) << 4) | level(p[1])).collect();
    let mut out = Vec::with_capacity(16 * 1024);
    out.extend_from_slice(&(w as u16).to_le_bytes());
    out.extend_from_slice(&(h as u16).to_le_bytes());
    let mut z = flate2::write::ZlibEncoder::new(out, flate2::Compression::fast());
    let _ = z.write_all(&packed);
    z.finish().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt() -> VideoFormat {
        VideoFormat {
            width: 16,
            height: 4,
            rate_num: 50,
            rate_den: 1,
            interlaced: false,
            depth: 10,
            colorimetry: "BT709".into(),
            tcs: "SDR".into(),
        }
    }

    fn pg(cb: u16, y0: u16, cr: u16, y1: u16) -> [u8; 5] {
        let v = ((cb as u64) << 30) | ((y0 as u64) << 20) | ((cr as u64) << 10) | y1 as u64;
        [(v >> 32) as u8, (v >> 24) as u8, (v >> 16) as u8, (v >> 8) as u8, v as u8]
    }

    /// A frame of one colour (stride = line bytes rounded up to 4).
    fn frame(f: &VideoFormat, cb: u16, y: u16, cr: u16) -> Vec<u8> {
        let mut d = vec![0u8; f.frame_bytes()];
        for l in 0..f.height as usize {
            for i in 0..f.width as usize / 2 {
                let o = l * f.stride() + i * 5;
                d[o..o + 5].copy_from_slice(&pg(cb, y, cr, y));
            }
        }
        d
    }

    #[test]
    fn white_is_100_percent_and_legal() {
        let f = fmt();
        let mut a = Accum::new();
        let l = a.analyse(&f, &frame(&f, 512, 940, 512), &[WfmMode::Luma, WfmMode::Rgb]);
        assert!((l.y_max - 100.0).abs() < 0.01 && (l.y_min - 100.0).abs() < 0.01);
        assert_eq!(l.y_over, 0.0);
        assert!(l.rgb_out < 0.01);
        // All luma hits in the 100 % row.
        let r = row(940);
        let hits: u32 = (0..WFM_W).map(|x| a.luma[r * WFM_W + x]).sum();
        assert_eq!(hits, 16 * 4);
        // Neutral: centre of the vectorscope.
        assert_eq!(a.vec[(VEC - 1 - 128) * VEC + 128], 8 * 4);
    }

    #[test]
    fn saturated_red_is_out_of_gamut_when_overdriven() {
        let f = fmt();
        let mut a = Accum::new();
        // 100 % red (BT.709): Y 250, Cb 409, Cr 960 — legal.
        let l = a.analyse(&f, &frame(&f, 409, 250, 960), &[WfmMode::Rgb]);
        assert!(l.rgb_out < 0.01, "{l:?}");
        // Same chroma on white luma: R, G, B far outside.
        let l = a.analyse(&f, &frame(&f, 409, 940, 960), &[]);
        assert!(l.rgb_out > 99.0);
        let t = trace(&a.vec, VEC, VEC);
        assert_eq!(&t[..4], &[0, 1, 0, 1]);
        let mut packed = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(&t[4..]), &mut packed).unwrap();
        assert_eq!(packed.len(), VEC * VEC / 2);
        // All 32 hits in one cell: full level, in the high or low nibble.
        let i = (VEC - 1 - (960 >> 2)) * VEC + (409 >> 2);
        let b = packed[i / 2];
        assert_eq!(if i % 2 == 0 { b >> 4 } else { b & 15 }, 15);
    }
}
