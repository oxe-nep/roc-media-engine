//! Multiviewer: a 4×4 mosaic of ST 2110 inputs as a sender source.
//!
//! Each input is shrunk straight into its tile by the receive worker that
//! assembled the frame (reading one source row per tile row and averaging
//! across, ~0.3 MB written per frame), so there is no GStreamer, GPU upload
//! or full-frame copy. A compositor thread assembles the tiles, draws labels,
//! audio meters, "NO SIGNAL" and a clock with a built-in bitmap font, and
//! hands a frame over whenever the transmit thread is about to need one —
//! production follows consumption, so nothing is repeated or dropped.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::format::VideoFormat;
use crate::tx::FrameQueue;

pub const COLS: usize = 4;
pub const ROWS: usize = 4;
/// Inputs older than this show as "NO SIGNAL".
const STALE: Duration = Duration::from_millis(400);

/// 10-bit YCbCr (BT.709 limited range).
#[derive(Clone, Copy)]
struct Color(u16, u16, u16);

const BLACK: Color = Color(64, 512, 512);
const GREY: Color = Color(160, 512, 512);
const PANEL: Color = Color(120, 512, 512);
const WHITE: Color = Color(940, 512, 512);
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
struct Picture {
    /// Width in pgroups (2 pixels each).
    w_pg: usize,
    h: usize,
    data: Vec<u8>,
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
    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, c: Color) {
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

    /// Draw `text` with the 5×7 font; each font dot is `s` pgroups wide and 2·s rows high.
    fn text(&mut self, x: usize, y: usize, s: usize, text: &str, c: Color) {
        for (i, ch) in text.chars().enumerate() {
            let g = glyph(ch);
            let gx = x + i * 6 * s;
            for (r, bits) in g.iter().enumerate() {
                for col in 0..5 {
                    if bits & (0x10 >> col) != 0 {
                        self.fill(gx + col * s, y + r * 2 * s, s, 2 * s, c);
                    }
                }
            }
        }
    }

    /// Text on a panel with a margin; returns the panel width in pgroups.
    fn label(&mut self, x: usize, y: usize, s: usize, text: &str, fg: Color, bg: Color) -> usize {
        let w = text.chars().count() * 6 * s + 2 * s;
        self.fill(x, y, w, 7 * 2 * s + 4 * s, bg);
        self.text(x + 2 * s, y + 2 * s, s, text, fg);
        w
    }
}

/// Shrink a source frame into `tile` (any 4:2:2 size → tile size): one
/// source row per tile row, four source pgroups averaged per tile pgroup.
fn scale_into(tile: &mut Picture, fmt: &VideoFormat, src: &[u8]) {
    let (pg_bytes, _) = fmt.pgroup();
    let src_pg = fmt.width as usize / 2;
    let stride = fmt.stride();
    let (tw, th) = (tile.w_pg, tile.h);
    let tstride = tile.stride();
    let rows = fmt.height as usize;
    // Precompute the four source pgroups for each tile pgroup.
    let cols: Vec<[usize; 4]> = (0..tw)
        .map(|tx| std::array::from_fn(|k| ((tx * 4 + k) * src_pg / (tw * 4)).min(src_pg - 1) * pg_bytes))
        .collect();
    for ty in 0..th {
        // Middle of the band of source rows this tile row covers.
        let sy = ((2 * ty + 1) * rows / (2 * th)).min(rows - 1);
        let line = &src[sy * stride..sy * stride + src_pg * pg_bytes];
        let out = &mut tile.data[ty * tstride..(ty + 1) * tstride];
        for (tx, c) in cols.iter().enumerate() {
            let a = read_pg(&line[c[0]..], fmt.depth);
            let b = read_pg(&line[c[1]..], fmt.depth);
            let d = read_pg(&line[c[2]..], fmt.depth);
            let e = read_pg(&line[c[3]..], fmt.depth);
            let y0 = (a[1] + a[3] + b[1] + b[3] + 2) / 4;
            let y1 = (d[1] + d[3] + e[1] + e[3] + 2) / 4;
            let cb = (a[0] + b[0] + d[0] + e[0] + 2) / 4;
            let cr = (a[2] + b[2] + d[2] + e[2] + 2) / 4;
            write_pg(&mut out[tx * 5..tx * 5 + 5], cb, y0, cr, y1);
        }
    }
}

struct Tile {
    device: u32,
    pic: Picture,
    last: Option<Instant>,
    format: String,
    /// Peak since the compositor last looked, ch 1/2, 0..1.
    peak: [f32; 2],
}

struct Shared {
    tiles: Vec<Mutex<Tile>>,
    tile_w_pg: usize,
    tile_h: usize,
}

static ACTIVE: LazyLock<Mutex<Vec<Arc<Shared>>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// From a receive worker: draw this frame of `device` into every multiviewer showing it.
pub fn offer_video(device: u32, fmt: &VideoFormat, data: &[u8]) {
    let mvs = ACTIVE.lock().clone();
    for mv in mvs {
        for t in mv.tiles.iter() {
            let mut t = t.lock();
            if t.device != device || data.len() < fmt.frame_bytes() {
                continue;
            }
            scale_into(&mut t.pic, fmt, data);
            t.last = Some(Instant::now());
            if t.format.is_empty() {
                t.format = fmt.describe().split(' ').next().unwrap_or("").to_ascii_uppercase();
            }
        }
    }
}

/// From a receive worker: audio of `device` (interleaved S32LE, 8 channels) for the meters.
pub fn offer_audio(device: u32, s32le_8ch: &[u8]) {
    let mvs = ACTIVE.lock();
    if mvs.is_empty() {
        return;
    }
    let mut peak = [0f32; 2];
    for f in s32le_8ch.chunks_exact(32) {
        for (ch, p) in peak.iter_mut().enumerate() {
            let v = i32::from_le_bytes([f[ch * 4], f[ch * 4 + 1], f[ch * 4 + 2], f[ch * 4 + 3]]);
            *p = p.max((v as f32 / i32::MAX as f32).abs());
        }
    }
    for mv in mvs.iter() {
        for t in mv.tiles.iter() {
            let mut t = t.lock();
            if t.device == device {
                t.peak = [t.peak[0].max(peak[0]), t.peak[1].max(peak[1])];
            }
        }
    }
}

/// A running multiviewer; dropping it stops the compositor.
pub struct Multiview {
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Multiview {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        ACTIVE.lock().retain(|m| !Arc::ptr_eq(m, &self.shared));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Multiview {
    /// Mosaic of `devices` (row by row, up to 16) in output format `out` (10-bit).
    pub fn start(devices: Vec<u32>, out: &VideoFormat, title: String) -> Result<(Multiview, FrameQueue), String> {
        if out.depth != 10 || out.interlaced || out.width % (COLS as u32 * 2) != 0 {
            return Err("multiviewer output must be progressive 10-bit".into());
        }
        let tile_w_pg = out.width as usize / 2 / COLS;
        let tile_h = out.height as usize / ROWS;
        let shared = Arc::new(Shared {
            tiles: devices
                .iter()
                .take(COLS * ROWS)
                .map(|&device| {
                    Mutex::new(Tile { device, pic: Picture::new(tile_w_pg, tile_h), last: None, format: String::new(), peak: [0.0; 2] })
                })
                .collect(),
            tile_w_pg,
            tile_h,
        });
        ACTIVE.lock().push(shared.clone());
        let queue = FrameQueue::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (sh, q, st, fmt) = (shared.clone(), queue.clone(), stop.clone(), out.clone());
        let thread = std::thread::Builder::new()
            .name("st2110-mv".into())
            .spawn(move || compositor(sh, fmt, q, st, title))
            .map_err(|e| format!("spawn multiviewer: {e}"))?;
        Ok((Multiview { shared, stop, thread: Some(thread) }, queue))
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

fn compositor(sh: Arc<Shared>, fmt: VideoFormat, queue: FrameQueue, stop: Arc<AtomicBool>, title: String) {
    let mut canvas = Picture::new(fmt.width as usize / 2, fmt.height as usize);
    let mut shown = vec![[0f32; 2]; sh.tiles.len()];
    let (tw, th) = (sh.tile_w_pg, sh.tile_h);
    let frame_bytes = fmt.frame_bytes();
    while !stop.load(Ordering::Relaxed) {
        // Keep one frame ready: compose only when the transmit side has taken it.
        if queue.len() >= 1 {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let stride = canvas.stride();
        for (i, t) in sh.tiles.iter().enumerate() {
            let (x0, y0) = ((i % COLS) * tw, (i / COLS) * th);
            let mut t = t.lock();
            let live = t.last.is_some_and(|l| l.elapsed() < STALE);
            if live {
                let ts = t.pic.stride();
                for r in 0..th {
                    let d = (y0 + r) * stride + x0 * 5;
                    canvas.data[d..d + ts].copy_from_slice(&t.pic.data[r * ts..(r + 1) * ts]);
                }
            }
            // Meters: fast attack, ~20 dB/s release.
            for ch in 0..2 {
                shown[i][ch] = if live { t.peak[ch].max(shown[i][ch] * 0.955) } else { 0.0 };
            }
            t.peak = [0.0; 2];
            let (device, format) = (t.device, t.format.clone());
            drop(t);
            if !live {
                canvas.fill(x0, y0, tw, th, GREY);
                canvas.text(x0 + tw / 2 - 27, y0 + th / 2 - 7, 1, "NO SIGNAL", RED);
            }
            // Label.
            let name = if live && !format.is_empty() { format!("RX {device}  {format}") } else { format!("RX {device}") };
            canvas.label(x0 + 4, y0 + th - 30, 1, &name, WHITE, PANEL);
            // Meters on the right edge.
            let mh = th - 24;
            for ch in 0..2 {
                let mx = x0 + tw - 9 + ch * 4;
                canvas.fill(mx, y0 + 12, 3, mh, BLACK);
                let n = meter_rows(shown[i][ch], mh);
                for r in 0..n {
                    let level = r as f32 / mh as f32; // 0 = -60 dB, 1 = 0 dB
                    let c = if level > 0.9 { RED } else if level > 0.7 { YELLOW } else { GREEN };
                    canvas.fill(mx, y0 + 12 + mh - 1 - r, 3, 1, c);
                }
            }
        }
        // Grid lines.
        for c in 1..COLS {
            canvas.fill(c * tw - 1, 0, 1, canvas.h, BLACK);
        }
        for r in 1..ROWS {
            canvas.fill(0, r * th - 2, canvas.w_pg, 4, BLACK);
        }
        // Title + clock, centred.
        let clock = chrono::Local::now().format("%H:%M:%S").to_string();
        let banner = format!("{}  {clock}", title.to_ascii_uppercase());
        let bw = banner.chars().count() * 12 + 4;
        canvas.label(canvas.w_pg.saturating_sub(bw) / 2, canvas.h / 2 - 18, 2, &banner, WHITE, BLACK);

        queue.push(Arc::from(&canvas.data[..frame_bytes]));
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
        let (mv, mut q) = Multiview::start(vec![9101, 9102], &out, "test".into()).unwrap();
        use crate::tx::VideoSource;
        let t0 = Instant::now();
        let first = loop {
            if let Some(f) = q.next_frame() {
                break f;
            }
            assert!(t0.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(first.len(), out.frame_bytes());
        // Tile 0 has no input: grey background at its top-left.
        assert_eq!(read_pg(&first[0..5], 10)[1], GREY.0);
        // Now feed device 9101 a white frame: tile 0 turns white.
        let mut src = vec![0u8; out.frame_bytes()];
        for pg in src.chunks_exact_mut(5) {
            write_pg(pg, 512, 940, 512, 940);
        }
        offer_video(9101, &out, &src);
        let _ = q.next_frame();
        let f = loop {
            if let Some(f) = q.next_frame() {
                break f;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(read_pg(&f[10 * out.stride() + 50..], 10)[1], 940);
        drop(mv);
    }
}
