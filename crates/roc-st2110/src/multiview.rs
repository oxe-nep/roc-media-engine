//! Multiviewer: a mosaic of ST 2110 inputs (1×1 to 4×4, any input in any
//! tile) as a sender source.
//!
//! The receive worker that assembled a frame only drops a reference to it
//! into its tile's in-box (the frame memory is shared, never copied). Scaler
//! threads, kept off the receive/transmit cores, shrink the newest frame of
//! each tile (one source row per tile row, two pgroups averaged per tile
//! pgroup); if they fall behind, a tile simply skips to the newest frame. A
//! compositor thread assembles the tiles, draws labels,
//! audio meters, "NO SIGNAL" and a clock with a built-in bitmap font, and
//! hands a frame over whenever the transmit thread is about to need one —
//! production follows consumption, so nothing is repeated or dropped.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::format::VideoFormat;
use crate::tx::{FrameQueue, FrameRef};

/// Scaler threads per multiviewer (at most one per tile).
const SCALERS: usize = 12;

/// Largest grid side (4×4 = 16 tiles).
pub const MAX_SIDE: usize = 4;

/// What a multiviewer shows: a `cols`×`rows` grid, tile i (row by row)
/// showing input `tiles[i]` (0 = empty), sound from input `audio`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MvSpec {
    pub cols: usize,
    pub rows: usize,
    pub tiles: Vec<u32>,
    pub audio: u32,
}

impl MvSpec {
    /// The classic 4×4 of inputs `first`..`first + 15`.
    pub fn block(first: u32) -> MvSpec {
        MvSpec { cols: MAX_SIDE, rows: MAX_SIDE, tiles: (first..first + 16).collect(), audio: first }
    }

    /// Parse what follows `multiview` in a sender source: nothing (4×4 from
    /// input 1), `:N` (4×4 from input N) or `:CxR:a,b,-,d[@A]` (tiles row by
    /// row, `-` or 0 = empty; sound from input A, else the first tile).
    pub fn parse(rest: &str) -> Result<MvSpec, String> {
        let bad = || format!("bad multiviewer source `multiview{rest}`");
        let rest = rest.trim();
        if rest.is_empty() {
            return Ok(Self::block(1));
        }
        let rest = rest.strip_prefix(':').ok_or_else(bad)?.trim();
        let Some((grid, list)) = rest.split_once(':') else {
            return rest.parse::<u32>().ok().filter(|n| *n > 0).map(Self::block).ok_or_else(bad);
        };
        let (c, r) = grid.trim().split_once(['x', 'X']).ok_or("multiviewer grid must be CxR, e.g. 3x3")?;
        let (cols, rows): (usize, usize) = (c.trim().parse().map_err(|_| bad())?, r.trim().parse().map_err(|_| bad())?);
        if !(1..=MAX_SIDE).contains(&cols) || !(1..=MAX_SIDE).contains(&rows) {
            return Err(format!("multiviewer grid is 1x1 to {MAX_SIDE}x{MAX_SIDE}"));
        }
        let (list, audio) = match list.split_once('@') {
            Some((l, a)) => (l, Some(a.trim().parse::<u32>().map_err(|_| bad())?)),
            None => (list, None),
        };
        let mut tiles = Vec::new();
        for t in list.split(',').map(str::trim) {
            tiles.push(if t.is_empty() || t == "-" { 0 } else { t.parse().map_err(|_| format!("bad multiviewer tile `{t}`"))? });
        }
        if tiles.len() > cols * rows {
            return Err(format!("{} tiles do not fit a {cols}x{rows} grid", tiles.len()));
        }
        tiles.resize(cols * rows, 0);
        let first = tiles.iter().copied().find(|&d| d > 0).ok_or("a multiviewer needs at least one input")?;
        Ok(MvSpec { cols, rows, tiles, audio: audio.filter(|&a| a > 0).unwrap_or(first) })
    }

    /// Inputs shown (no empties, no repeats), in tile order.
    pub fn inputs(&self) -> Vec<u32> {
        let mut v: Vec<u32> = Vec::new();
        for &d in &self.tiles {
            if d > 0 && !v.contains(&d) {
                v.push(d);
            }
        }
        v
    }
}
/// Inputs older than this show as "NO SIGNAL".
const STALE: Duration = Duration::from_millis(400);

/// 10-bit YCbCr (BT.709 limited range).
#[derive(Clone, Copy)]
pub(crate) struct Color(pub u16, pub u16, pub u16);

const BLACK: Color = Color(64, 512, 512);
const PANEL: Color = Color(120, 512, 512);
pub(crate) const WHITE: Color = Color(940, 512, 512);
const GREEN: Color = Color(690, 167, 105);
const YELLOW: Color = Color(877, 64, 553);
const RED: Color = Color(250, 409, 960);

/// Pack/unpack 4:2:2 pgroups (2 pixels) of UYVP (10-bit, 5 bytes) or UYVY (8-bit, 4 bytes).
#[inline]
fn read_pg(p: &[u8], depth: u8) -> [u16; 4] {
    if depth == 8 {
        [(p[0] as u16) << 2, (p[1] as u16) << 2, (p[2] as u16) << 2, (p[3] as u16) << 2]
    } else {
        let v = ((p[0] as u64) << 32) | ((p[1] as u64) << 24) | ((p[2] as u64) << 16) | ((p[3] as u64) << 8) | p[4] as u64;
        [(v >> 30) as u16 & 0x3ff, (v >> 20) as u16 & 0x3ff, (v >> 10) as u16 & 0x3ff, v as u16 & 0x3ff]
    }
}

#[inline]
fn write_pg(p: &mut [u8], cb: u16, y0: u16, cr: u16, y1: u16) {
    let v = ((cb as u64 & 0x3ff) << 30) | ((y0 as u64 & 0x3ff) << 20) | ((cr as u64 & 0x3ff) << 10) | (y1 as u64 & 0x3ff);
    p[0] = (v >> 32) as u8;
    p[1] = (v >> 24) as u8;
    p[2] = (v >> 16) as u8;
    p[3] = (v >> 8) as u8;
    p[4] = v as u8;
}

/// A 10-bit UYVP picture (the output canvas or one tile).
pub(crate) struct Picture {
    /// Width in pgroups (2 pixels each).
    pub w_pg: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

impl Picture {
    fn new(w_pg: usize, h: usize) -> Self {
        let mut p = Picture { w_pg, h, data: vec![0; w_pg * 5 * h] };
        p.fill(0, 0, w_pg, h, BLACK);
        p
    }

    fn stride(&self) -> usize {
        self.w_pg * 5
    }

    /// Fill pgroups [x, x+w) × rows [y, y+h), clipped.
    /// Darken a box towards black by `amount` (0 = unchanged, 1 = black, neutral chroma).
    pub(crate) fn dim(&mut self, x: usize, y: usize, w: usize, h: usize, amount: f32) {
        let stride = self.stride();
        let k = ((1.0 - amount.clamp(0.0, 1.0)) * 256.0) as i32;
        let f = |v: u16, base: i32| (base + (((v as i32 - base) * k) >> 8)) as u16;
        for row in y..(y + h).min(self.h) {
            for col in x..(x + w).min(self.w_pg) {
                let o = row * stride + col * 5;
                let [cb, y0, cr, y1] = read_pg(&self.data[o..o + 5], 10);
                write_pg(&mut self.data[o..o + 5], f(cb, 512), f(y0, 64), f(cr, 512), f(y1, 64));
            }
        }
    }

    pub(crate) fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, c: Color) {
        let mut pg = [0u8; 5];
        write_pg(&mut pg, c.1, c.0, c.2, c.0);
        let stride = self.stride();
        for row in y..(y + h).min(self.h) {
            for col in x..(x + w).min(self.w_pg) {
                let o = row * stride + col * 5;
                self.data[o..o + 5].copy_from_slice(&pg);
            }
        }
    }
}

/// Anti-aliased text: rendered once per (text, size, weight) from a system
/// TrueType font, then blended; falls back to the 5×7 bitmap font.
pub(crate) struct Mask {
    /// Width in pixels (even), height in rows, coverage 0..255.
    pub w: usize,
    pub h: usize,
    a: Vec<u8>,
}

pub(crate) struct Fonts {
    bold: Option<ab_glyph::FontArc>,
    regular: Option<ab_glyph::FontArc>,
    cache: std::collections::HashMap<(String, u32, bool), Mask>,
}

const BOLD_FONTS: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
];
const REGULAR_FONTS: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
];

fn load_font(paths: &[&str]) -> Option<ab_glyph::FontArc> {
    paths.iter().find_map(|p| ab_glyph::FontArc::try_from_vec(std::fs::read(p).ok()?).ok())
}

impl Fonts {
    pub(crate) fn load() -> Fonts {
        let bold = load_font(BOLD_FONTS);
        if bold.is_none() {
            tracing::warn!("multiviewer: no TrueType font found; using the bitmap font");
        }
        Fonts { bold, regular: load_font(REGULAR_FONTS), cache: Default::default() }
    }

    pub(crate) fn mask(&mut self, text: &str, px: f32, bold: bool) -> &Mask {
        let key = (text.to_string(), px as u32, bold);
        if !self.cache.contains_key(&key) {
            let font = if bold { self.bold.as_ref() } else { self.regular.as_ref().or(self.bold.as_ref()) };
            let m = match font {
                Some(f) => render_text(f, px, text),
                None => bitmap_text(text, (px / 14.0).max(1.0) as usize),
            };
            if self.cache.len() > 512 {
                self.cache.clear();
            }
            self.cache.insert(key.clone(), m);
        }
        &self.cache[&key]
    }
}

fn render_text(font: &ab_glyph::FontArc, px: f32, text: &str) -> Mask {
    use ab_glyph::{point, Font, ScaleFont};
    let sf = font.as_scaled(px);
    let ascent = sf.ascent();
    let h = (ascent - sf.descent()).ceil() as usize + 1;
    let mut caret = 0.0f32;
    let mut last = None;
    let mut glyphs = Vec::new();
    for c in text.chars() {
        let id = sf.glyph_id(c);
        if let Some(prev) = last {
            caret += sf.kern(prev, id);
        }
        glyphs.push(id.with_scale_and_position(px, point(caret, ascent)));
        caret += sf.h_advance(id);
        last = Some(id);
    }
    let w = ((caret.ceil() as usize) + 2 + 1) & !1;
    let mut a = vec![0u8; w * h];
    for g in glyphs {
        if let Some(o) = font.outline_glyph(g) {
            let b = o.px_bounds();
            o.draw(|x, y, cov| {
                let (gx, gy) = (b.min.x as i32 + x as i32, b.min.y as i32 + y as i32);
                if gx >= 0 && gy >= 0 && (gx as usize) < w && (gy as usize) < h {
                    let p = &mut a[gy as usize * w + gx as usize];
                    *p = (*p).max((cov.clamp(0.0, 1.0) * 255.0) as u8);
                }
            });
        }
    }
    Mask { w, h, a }
}

/// The 5×7 font as a mask (fallback), `s` pixels per dot.
fn bitmap_text(text: &str, s: usize) -> Mask {
    let n = text.chars().count();
    let (w, h) = ((n * 6 * s + 1) & !1, 7 * s);
    let mut a = vec![0u8; w.max(2) * h];
    for (i, ch) in text.chars().enumerate() {
        for (r, bits) in glyph(ch).iter().enumerate() {
            for col in 0..5 {
                if bits & (0x10 >> col) != 0 {
                    for dy in 0..s {
                        for dx in 0..s {
                            a[(r * s + dy) * w + i * 6 * s + col * s + dx] = 255;
                        }
                    }
                }
            }
        }
    }
    Mask { w: w.max(2), h, a }
}

impl Picture {
    /// Blend `m` in colour `c` at pixel (x, y) (x rounded down to even).
    pub(crate) fn draw_mask(&mut self, x: usize, y: usize, m: &Mask, c: Color) {
        let x_pg = x / 2;
        let stride = self.stride();
        for r in 0..m.h {
            let row = y + r;
            if row >= self.h {
                break;
            }
            for j in 0..m.w / 2 {
                let col = x_pg + j;
                if col >= self.w_pg {
                    break;
                }
                let (a0, a1) = (m.a[r * m.w + 2 * j] as u32, m.a[r * m.w + 2 * j + 1] as u32);
                if a0 == 0 && a1 == 0 {
                    continue;
                }
                let o = row * stride + col * 5;
                let [cb, y0, cr, y1] = read_pg(&self.data[o..o + 5], 10);
                let mix = |bg: u16, fg: u16, a: u32| ((bg as u32 * (255 - a) + fg as u32 * a) / 255) as u16;
                let ac = (a0 + a1) / 2;
                write_pg(&mut self.data[o..o + 5], mix(cb, c.1, ac), mix(y0, c.0, a0), mix(cr, c.2, ac), mix(y1, c.0, a1));
            }
        }
    }
}

/// Shrink a source frame into `tile` (any 4:2:2 size → tile size) with an
/// area average: every source pixel counts towards the output pixel it falls
/// in, so the picture is as sharp as the size allows without aliasing.
fn scale_into(tile: &mut Picture, fmt: &VideoFormat, src: &[u8]) {
    let (pg_bytes, _) = fmt.pgroup();
    let src_pg = fmt.width as usize / 2;
    let src_px = src_pg * 2;
    let stride = fmt.stride();
    let (tw, th) = (tile.w_pg, tile.h);
    let out_px = tw * 2;
    let tstride = tile.stride();
    let rows = fmt.height as usize;
    // Source pixel → output pixel, and how many source pixels / pgroups each output takes.
    let map: Vec<u32> = (0..src_px).map(|x| (x * out_px / src_px) as u32).collect();
    let mut y_n = vec![0u32; out_px];
    let mut c_n = vec![0u32; tw];
    for pg in 0..src_pg {
        y_n[map[2 * pg] as usize] += 1;
        y_n[map[2 * pg + 1] as usize] += 1;
        c_n[map[2 * pg] as usize / 2] += 1;
    }
    let mut ys = vec![0u32; out_px];
    let mut cbs = vec![0u32; tw];
    let mut crs = vec![0u32; tw];
    for ty in 0..th {
        let (r0, r1) = (ty * rows / th, ((ty + 1) * rows / th).max(ty * rows / th + 1).min(rows));
        ys.fill(0);
        cbs.fill(0);
        crs.fill(0);
        for sy in r0..r1 {
            let line = &src[sy * stride..sy * stride + src_pg * pg_bytes];
            for pg in 0..src_pg {
                let p = read_pg(&line[pg * pg_bytes..], fmt.depth);
                let (o0, o1) = (map[2 * pg] as usize, map[2 * pg + 1] as usize);
                ys[o0] += p[1] as u32;
                ys[o1] += p[3] as u32;
                let c = o0 / 2;
                cbs[c] += p[0] as u32;
                crs[c] += p[2] as u32;
            }
        }
        let nr = (r1 - r0) as u32;
        let out = &mut tile.data[ty * tstride..(ty + 1) * tstride];
        let avg = |sum: u32, n: u32| ((sum + n / 2) / n.max(1)) as u16;
        for tx in 0..tw {
            write_pg(
                &mut out[tx * 5..tx * 5 + 5],
                avg(cbs[tx], c_n[tx] * nr),
                avg(ys[2 * tx], y_n[2 * tx] * nr),
                avg(crs[tx], c_n[tx] * nr),
                avg(ys[2 * tx + 1], y_n[2 * tx + 1] * nr),
            );
        }
    }
}

struct Tile {
    device: u32,
    /// Newest frame not yet scaled.
    pending: Option<(VideoFormat, FrameRef)>,
    pic: Picture,
    last: Option<Instant>,
    format: String,
    /// Peak since the compositor last looked, ch 1/2, 0..1.
    peak: [f32; METERS],
    /// Audio channels of this input (meters beyond are drawn idle).
    channels: usize,
}

struct Shared {
    /// Input per tile (0 = empty).
    devices: Vec<u32>,
    cols: usize,
    rows: usize,
    tiles: Vec<Mutex<Tile>>,
    tile_w_pg: usize,
    tile_h: usize,
}

static ACTIVE: LazyLock<Mutex<Vec<Arc<Shared>>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// `ACTIVE.len()`, read without the lock on the receive workers' hot path
/// (set under the lock wherever `ACTIVE` changes).
static ACTIVE_N: AtomicUsize = AtomicUsize::new(0);

/// What the engine knows about the channel on input N (UMD text, REC tally).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tally {
    pub name: Option<String>,
    pub recording: bool,
}

static TALLIES: LazyLock<Mutex<std::collections::HashMap<u32, Tally>>> = LazyLock::new(Default::default);

/// Replace the tally table (input device → tally). Called by the engine.
pub fn set_tallies(t: std::collections::HashMap<u32, Tally>) {
    *TALLIES.lock() = t;
}

/// Is `device` on any multiviewer?
pub fn wants(device: u32) -> bool {
    device > 0 && ACTIVE_N.load(Ordering::Relaxed) > 0 && ACTIVE.lock().iter().any(|m| m.devices.contains(&device))
}

/// From a receive worker: the newest frame of `device` (a reference; the
/// scaler threads do the work).
pub fn offer_video(device: u32, fmt: &VideoFormat, frame: &FrameRef) {
    if ACTIVE_N.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mvs = ACTIVE.lock();
    for mv in mvs.iter() {
        for (i, _) in mv.devices.iter().enumerate().filter(|(_, d)| **d == device) {
            mv.tiles[i].lock().pending = Some((fmt.clone(), frame.clone()));
        }
    }
}

/// Scaler thread `idx` of `n`: tiles idx, idx+n, ...
fn scaler(sh: Arc<Shared>, idx: usize, n: usize, stop: Arc<AtomicBool>) {
    let mine: Vec<usize> = (idx..sh.tiles.len()).step_by(n).collect();
    let mut scratch: Vec<Picture> = mine.iter().map(|_| Picture::new(sh.tile_w_pg, sh.tile_h)).collect();
    while !stop.load(Ordering::Relaxed) {
        let mut did = false;
        for (k, &i) in mine.iter().enumerate() {
            let Some((fmt, frame)) = sh.tiles[i].lock().pending.take() else { continue };
            scale_into(&mut scratch[k], &fmt, (*frame).as_ref());
            drop(frame); // back to the receive pool as soon as possible
            let mut t = sh.tiles[i].lock();
            std::mem::swap(&mut t.pic, &mut scratch[k]);
            t.last = Some(Instant::now());
            t.format = fmt.describe().split(' ').next().unwrap_or("").to_ascii_uppercase();
            did = true;
        }
        if !did {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Keep the calling thread off `cpus` (the busy-polling receive/transmit cores).
#[cfg(feature = "dpdk")]
fn avoid_cpus(cpus: &[u32]) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return;
        }
        for &c in cpus {
            libc::CPU_CLR(c as usize, &mut set);
        }
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

#[cfg(not(feature = "dpdk"))]
fn avoid_cpus(_cpus: &[u32]) {}

/// From a receive worker: audio of `device` (interleaved S32LE, 8 channels) for the meters.
pub fn offer_peaks(device: u32, peaks: &[f32]) {
    if ACTIVE_N.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mvs = ACTIVE.lock();
    for mv in mvs.iter() {
        for (i, _) in mv.devices.iter().enumerate().filter(|(_, d)| **d == device) {
            let mut t = mv.tiles[i].lock();
            t.channels = peaks.len().min(METERS);
            for (p, v) in t.peak.iter_mut().zip(peaks) {
                *p = p.max(*v);
            }
        }
    }
}

/// From a receive worker: audio of `device` (interleaved S32LE, 8 channels) for the meters.
pub fn offer_audio(device: u32, s32le_8ch: &[u8]) {
    if ACTIVE_N.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut peak = [0f32; METERS];
    for f in s32le_8ch.chunks_exact(32) {
        for (ch, p) in peak.iter_mut().enumerate() {
            let v = i32::from_le_bytes([f[ch * 4], f[ch * 4 + 1], f[ch * 4 + 2], f[ch * 4 + 3]]);
            *p = p.max((v as f32 / i32::MAX as f32).abs());
        }
    }
    offer_peaks(device, &peak);
}

/// A running multiviewer; dropping it stops the compositor.
pub struct Multiview {
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Drop for Multiview {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        {
            let mut a = ACTIVE.lock();
            a.retain(|m| !Arc::ptr_eq(m, &self.shared));
            ACTIVE_N.store(a.len(), Ordering::Relaxed);
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Multiview {
    /// Mosaic `spec` in output format `out` (10-bit progressive). Its
    /// threads stay off `avoid` (receive/transmit cores).
    pub fn start(spec: &MvSpec, out: &VideoFormat, avoid: Vec<u32>) -> Result<(Multiview, FrameQueue), String> {
        if out.depth != 10 || out.interlaced || out.width < 1280 {
            return Err("multiviewer output must be progressive 10-bit, at least 1280 wide".into());
        }
        let (cols, rows) = (spec.cols.clamp(1, MAX_SIDE), spec.rows.clamp(1, MAX_SIDE));
        let layout = Layout::new(out, cols, rows);
        let (tile_w_pg, tile_h) = (layout.pic_w_pg, layout.pic_h);
        let mut devices = spec.tiles.clone();
        devices.resize(cols * rows, 0);
        let shared = Arc::new(Shared {
            devices: devices.clone(),
            cols,
            rows,
            tiles: devices
                .iter()
                .map(|&device| {
                    Mutex::new(Tile {
                        device,
                        pending: None,
                        pic: Picture::new(tile_w_pg, tile_h),
                        last: None,
                        format: String::new(),
                        peak: [0.0; METERS],
                        channels: 0,
                    })
                })
                .collect(),
            tile_w_pg,
            tile_h,
        });
        {
            let mut a = ACTIVE.lock();
            a.push(shared.clone());
            ACTIVE_N.store(a.len(), Ordering::Relaxed);
        }
        let queue = FrameQueue::default();
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        let (sh, q, st, fmt, av) = (shared.clone(), queue.clone(), stop.clone(), out.clone(), avoid.clone());
        threads.push(
            std::thread::Builder::new()
                .name("st2110-mv".into())
                .spawn(move || {
                    avoid_cpus(&av);
                    compositor(sh, fmt, q, st)
                })
                .map_err(|e| format!("spawn multiviewer: {e}"))?,
        );
        let n = SCALERS.min(devices.len()).max(1);
        for idx in 0..n {
            let (sh, st, av) = (shared.clone(), stop.clone(), avoid.clone());
            threads.push(
                std::thread::Builder::new()
                    .name(format!("st2110-mvs{idx}"))
                    .spawn(move || {
                        avoid_cpus(&av);
                        scaler(sh, idx, n, st)
                    })
                    .map_err(|e| format!("spawn multiviewer scaler: {e}"))?,
            );
        }
        Ok((Multiview { shared, stop, threads }, queue))
    }
}

/// Meter height for a peak (0..1): −60..0 dBFS over `h` rows.
fn meter_rows(peak: f32, h: usize) -> usize {
    if peak <= 0.0 {
        return 0;
    }
    let db = 20.0 * peak.log10();
    (((db + 60.0) / 60.0).clamp(0.0, 1.0) * h as f32) as usize
}

/// Audio meters shown per tile, and their width in pgroups (bar 4 + gap 2).
pub const METERS: usize = 8;
const METER_PG: usize = 3;
const BAR_PG: usize = 2;
/// Rows under the meters for the channel numbers (at text scale 1).
const METER_LABEL_H: usize = 18;

/// Cell layout: picture (16:9) top-left, UMD under it, meters to the right.
struct Layout {
    tile_w_pg: usize,
    tile_h: usize,
    pic_x: usize,
    pic_y: usize,
    pic_w_pg: usize,
    pic_h: usize,
    meter_x: usize,
    /// Text size factor: 1 for a 4×4 at 1080 lines, up to 2 for big tiles.
    text: f32,
}

impl Layout {
    fn new(fmt: &VideoFormat, cols: usize, rows: usize) -> Layout {
        let tile_w_pg = fmt.width as usize / 2 / cols;
        let tile_h = fmt.height as usize / rows;
        let text = (tile_h as f32 / 270.0).clamp(1.0, 2.0);
        let umd = (32.0 * text) as usize;
        // Picture as large as the UMD and the meters allow.
        let pic_w_pg = (tile_w_pg - METERS * METER_PG - 5).min((tile_h - 2 - umd) * 16 / 9 / 2);
        let pic_h = pic_w_pg * 2 * 9 / 16;
        Layout { tile_w_pg, tile_h, pic_x: 2, pic_y: 2, pic_w_pg, pic_h, meter_x: 2 + pic_w_pg + 2, text }
    }
}

fn compositor(sh: Arc<Shared>, fmt: VideoFormat, queue: FrameQueue, stop: Arc<AtomicBool>) {
    let mut canvas = Picture::new(fmt.width as usize / 2, fmt.height as usize);
    let mut shown = vec![[0f32; METERS]; sh.tiles.len()];
    let l = Layout::new(&fmt, sh.cols, sh.rows);
    let (tw, th) = (l.tile_w_pg, l.tile_h);
    let px_of = |p: f32| p * l.text;
    let frame_bytes = fmt.frame_bytes();
    let mh = th - 4 - (METER_LABEL_H as f32 * l.text) as usize; // meter height
    let mut fonts = Fonts::load();
    while !stop.load(Ordering::Relaxed) {
        // Keep one frame ready: compose only when the transmit side has taken it.
        if !queue.is_empty() {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        canvas.fill(0, 0, canvas.w_pg, canvas.h, BLACK);
        let stride = canvas.stride();
        let tallies = TALLIES.lock().clone();
        for (i, t) in sh.tiles.iter().enumerate() {
            if sh.devices[i] == 0 {
                continue; // empty tile: black
            }
            let (x0, y0) = ((i % sh.cols) * tw, (i / sh.cols) * th);
            let (px, py) = (x0 + l.pic_x, y0 + l.pic_y);
            let mut t = t.lock();
            let live = t.last.is_some_and(|last| last.elapsed() < STALE);
            if live {
                let ts = t.pic.stride();
                for r in 0..l.pic_h.min(t.pic.h) {
                    let d = (py + r) * stride + px * 5;
                    canvas.data[d..d + ts].copy_from_slice(&t.pic.data[r * ts..(r + 1) * ts]);
                }
            }
            // Meters: fast attack, ~20 dB/s release.
            let channels = t.channels;
            for ch in 0..METERS {
                shown[i][ch] = if live && ch < channels { t.peak[ch].max(shown[i][ch] * 0.955) } else { 0.0 };
            }
            t.peak = [0.0; METERS];
            let (device, format) = (t.device, t.format.clone());
            drop(t);
            if !live {
                canvas.fill(px, py, l.pic_w_pg, l.pic_h, Color(100, 512, 512));
                let m = fonts.mask("NO SIGNAL", px_of(34.0), true);
                canvas.draw_mask(px * 2 + (l.pic_w_pg * 2).saturating_sub(m.w) / 2, py + (l.pic_h.saturating_sub(m.h)) / 2, m, RED);
            }
            let tally = tallies.get(&device).cloned().unwrap_or_default();
            // UMD under the picture: channel name, format, REC.
            let umd_y = py + l.pic_h + 3;
            let umd_h = th - l.pic_h - l.pic_y - 5;
            canvas.fill(px, umd_y, l.pic_w_pg, umd_h, PANEL);
            let label = tally.name.clone().unwrap_or_else(|| format!("RX {device}"));
            let name = fonts.mask(&label, px_of(24.0), true);
            canvas.draw_mask(px * 2 + 10, umd_y + umd_h.saturating_sub(name.h) / 2, name, WHITE);
            let mut right = (px + l.pic_w_pg) * 2 - 8;
            if tally.recording {
                let r = fonts.mask("REC", px_of(19.0), true);
                let (rw, rh) = (r.w + 16, r.h + 6);
                let rx = right - rw;
                let ry = umd_y + umd_h.saturating_sub(rh) / 2;
                canvas.fill(rx / 2, ry, rw / 2, rh, RED);
                canvas.draw_mask(rx + 8, ry + 3, r, WHITE);
                right = rx - 10;
            }
            if live && !format.is_empty() {
                let f = fonts.mask(&format, px_of(20.0), false);
                canvas.draw_mask(right.saturating_sub(f.w), umd_y + umd_h.saturating_sub(f.h) / 2, f, Color(700, 512, 512));
            }
            // Meters to the right of the picture, channel number under each.
            for ch in 0..METERS {
                let mx = x0 + l.meter_x + ch * METER_PG;
                let my = y0 + 2;
                let active = ch < channels;
                canvas.fill(mx, my, BAR_PG, mh, if active { Color(90, 512, 512) } else { Color(72, 512, 512) });
                let n = meter_rows(shown[i][ch], mh);
                for r in 0..n {
                    let level = r as f32 / mh as f32; // 0 = -60 dB, 1 = 0 dB
                    let c = if level > 0.9 { RED } else if level > 0.7 { YELLOW } else { GREEN };
                    canvas.fill(mx, my + mh - 1 - r, BAR_PG, 1, c);
                }
                // -18 dBFS reference tick.
                canvas.fill(mx, my + mh - 1 - (mh * 42 / 60), BAR_PG, 1, WHITE);
                let num = fonts.mask(&(ch + 1).to_string(), px_of(12.0), false);
                let cx = mx * 2 + BAR_PG; // bar centre in pixels
                canvas.draw_mask(cx.saturating_sub(num.w / 2), my + mh + 3, num, Color(640, 512, 512));
            }
        }
        queue.push(Arc::new(canvas.data[..frame_bytes].to_vec()));
    }
}

/// 5×7 font, bit 4 = leftmost column. Unknown characters draw as blank.
fn glyph(c: char) -> [u8; 7] {
    match c.to_ascii_uppercase() {
        '0' => [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
        '1' => [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
        '2' => [0x0e, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1f],
        '3' => [0x1f, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0e],
        '4' => [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
        '5' => [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
        '6' => [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
        '7' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
        '9' => [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
        'A' => [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'B' => [0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e],
        'C' => [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
        'D' => [0x1c, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1c],
        'E' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        'F' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10],
        'G' => [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f],
        'H' => [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'I' => [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0c],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
        'M' => [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'P' => [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
        'Q' => [0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d],
        'R' => [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        'S' => [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
        'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0a],
        'X' => [0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x11, 0x0a, 0x04, 0x04, 0x04],
        'Z' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f],
        ':' => [0x00, 0x0c, 0x0c, 0x00, 0x0c, 0x0c, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x0c],
        '/' => [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(w: u32, h: u32) -> VideoFormat {
        crate::format::parse_fmtp(&format!("sampling=YCbCr-4:2:2; width={w}; height={h}; exactframerate=50; depth=10")).unwrap()
    }

    #[test]
    fn pgroup_roundtrip() {
        let mut p = [0u8; 5];
        write_pg(&mut p, 512, 64, 513, 940);
        assert_eq!(read_pg(&p, 10), [512, 64, 513, 940]);
        assert_eq!(read_pg(&[0x80, 0x10, 0x80, 0x10], 8), [512, 64, 512, 64]);
    }

    #[test]
    fn scaling_keeps_flat_colour_and_handles_720p() {
        for (w, h) in [(1920, 1080), (1280, 720)] {
            let f = fmt(w, h);
            let mut src = vec![0u8; f.frame_bytes()];
            for row in src.chunks_exact_mut(f.stride()) {
                for pg in row[..f.line_bytes()].chunks_exact_mut(5) {
                    write_pg(pg, 300, 700, 600, 700);
                }
            }
            let mut tile = Picture::new(240, 270);
            scale_into(&mut tile, &f, &src);
            assert_eq!(read_pg(&tile.data[0..5], 10), [300, 700, 600, 700]);
            let last = tile.data.len() - 5;
            assert_eq!(read_pg(&tile.data[last..], 10), [300, 700, 600, 700]);
        }
    }

    #[test]
    fn composes_on_demand_with_no_signal_tiles() {
        let out = fmt(1920, 1080);
        let spec = MvSpec { cols: 4, rows: 4, tiles: vec![9101, 9102], audio: 9101 };
        let (mv, mut q) = Multiview::start(&spec, &out, vec![]).unwrap();
        use crate::tx::VideoSource;
        let t0 = Instant::now();
        let first = loop {
            if let Some(f) = q.next_frame() {
                break f;
            }
            assert!(t0.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(1));
        };
        let first: &[u8] = (*first).as_ref();
        assert_eq!(first.len(), out.frame_bytes());
        // Tile 0 has no input: its picture area is the NO SIGNAL grey.
        assert_eq!(read_pg(&first[10 * out.stride() + 50..], 10)[1], 100);
        // Now feed device 9101 a white frame: tile 0 turns white.
        let mut src = vec![0u8; out.frame_bytes()];
        for pg in src.chunks_exact_mut(5) {
            write_pg(pg, 512, 940, 512, 940);
        }
        assert!(wants(9101) && !wants(9103));
        let src: FrameRef = Arc::new(src);
        offer_video(9101, &out, &src);
        let t0 = Instant::now();
        loop {
            let _ = q.next_frame();
            std::thread::sleep(Duration::from_millis(3));
            if let Some(f) = q.next_frame() {
                let f: &[u8] = (*f).as_ref();
                if read_pg(&f[10 * out.stride() + 50..], 10)[1] == 940 {
                    break;
                }
            }
            assert!(t0.elapsed() < Duration::from_secs(2), "tile never turned white");
        }
        drop(mv);
    }

    #[test]
    fn parses_specs() {
        assert_eq!(MvSpec::parse("").unwrap(), MvSpec::block(1));
        assert_eq!(MvSpec::parse(":17").unwrap(), MvSpec::block(17));
        let s = MvSpec::parse(":2x2:3,-,0,7@7").unwrap();
        assert_eq!(s, MvSpec { cols: 2, rows: 2, tiles: vec![3, 0, 0, 7], audio: 7 });
        let s = MvSpec::parse(":3x2:5,6").unwrap();
        assert_eq!((s.tiles.len(), s.audio, s.inputs()), (6, 5, vec![5, 6]));
        assert!(MvSpec::parse(":5x5:1").is_err());
        assert!(MvSpec::parse(":2x2:1,2,3,4,5").is_err());
        assert!(MvSpec::parse(":2x2:-,-").is_err());
        assert!(MvSpec::parse(":0").is_err());
        assert!(MvSpec::parse("x").is_err());
    }

    #[test]
    fn empty_tiles_stay_black_in_a_2x2() {
        let out = fmt(1920, 1080);
        let spec = MvSpec::parse(":2x2:-,9201").unwrap();
        let (mv, mut q) = Multiview::start(&spec, &out, vec![]).unwrap();
        use crate::tx::VideoSource;
        let t0 = Instant::now();
        let f = loop {
            if let Some(f) = q.next_frame() {
                break f;
            }
            assert!(t0.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(1));
        };
        let f: &[u8] = (*f).as_ref();
        let luma = |x_pg: usize, y: usize| read_pg(&f[y * out.stride() + x_pg * 5..], 10)[1];
        assert_eq!(luma(50, 10), 64, "tile 0 is empty: black");
        assert_eq!(luma(480 + 50, 10), 100, "tile 1 has no signal yet: grey");
        assert!(wants(9201) && !wants(0));
        drop(mv);
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    #[test]
    #[ignore]
    fn scale_cost() {
        let f = crate::format::parse_fmtp("sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=50; depth=10").unwrap();
        let src = vec![0x5au8; f.frame_bytes()];
        let mut tile = Picture::new(240, 270);
        let t = Instant::now();
        for _ in 0..200 {
            scale_into(&mut tile, &f, &src);
        }
        eprintln!("scale_into: {:?} per frame", t.elapsed() / 200);

    }
}
