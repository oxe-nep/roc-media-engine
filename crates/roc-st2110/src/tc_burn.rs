//! Timecode inserter: an ST 2110 input played out again with time-of-day
//! timecode burnt into the picture.
//!
//! The input's frames come from a pass-through tap; each one is copied,
//! the timecode box is drawn straight into the 10-bit picture, and the
//! result goes to the sender's frame queue. No GStreamer, no format
//! conversion: one copy and a small text box per frame.
//!
//! The engine steers it through [`set_control`] (which input, timecode on or
//! off, where and how big): read every frame, so changes need no restart.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use serde::Serialize;

use crate::format::VideoFormat;
use crate::multiview::{Fonts, Picture, WHITE};
use crate::tap::TapGuard;
use crate::tx::{FrameQueue, FrameRef, VideoSource};

/// What the timecode output should do.
#[derive(Clone, Debug, PartialEq)]
pub struct TcControl {
    /// Input to play out; `None` = the sender's configured `tc:N`.
    pub input: Option<u32>,
    /// Burn the timecode in (off = the clean input).
    pub enabled: bool,
    pub style: TcStyle,
    /// External timecode: text `HH:MM:SS[:FF]` in UDP datagrams to this
    /// port. `None` = time of day.
    pub external_udp: Option<u16>,
}

impl Default for TcControl {
    fn default() -> Self {
        TcControl { input: None, enabled: true, style: TcStyle::default(), external_udp: None }
    }
}

/// What the timecode output is doing.
#[derive(Clone, Debug, Serialize)]
pub struct TcOutput {
    /// Sender device.
    pub sender: u32,
    /// Input played out.
    pub input: u32,
    pub enabled: bool,
    /// Last timecode drawn.
    pub timecode: Option<String>,
    /// Sender format, e.g. `1080i50 10-bit 4:2:2`.
    pub format: String,
    /// `tod` or `external`.
    pub source: &'static str,
    pub error: Option<String>,
}

static CONTROL: LazyLock<Mutex<TcControl>> = LazyLock::new(Default::default);
static OUTPUT: LazyLock<Mutex<Option<TcOutput>>> = LazyLock::new(Default::default);

pub fn set_control(c: TcControl) {
    external::listen(c.external_udp);
    *CONTROL.lock() = c;
}

/// External timecode from UDP text datagrams (same format as the DeckLink
/// TC loop): one listener, for the port the control names.
mod external {
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, LazyLock};
    use std::time::Duration;

    use parking_lot::Mutex;

    struct Listener {
        port: u16,
        stop: Arc<AtomicBool>,
    }

    static LISTENER: LazyLock<Mutex<Option<Listener>>> = LazyLock::new(Default::default);
    /// Latest timecode received (`HH:MM:SS`), or why there is none.
    pub static LATEST: LazyLock<Mutex<Result<Option<String>, String>>> = LazyLock::new(|| Mutex::new(Ok(None)));

    pub fn listen(port: Option<u16>) {
        let mut l = LISTENER.lock();
        if l.as_ref().map(|l| l.port) == port {
            return;
        }
        if let Some(old) = l.take() {
            old.stop.store(true, Ordering::Relaxed);
        }
        *LATEST.lock() = Ok(None);
        let Some(port) = port else { return };
        // The old socket closes within its 250 ms read timeout; retry the bind briefly.
        let mut sock = None;
        for _ in 0..8 {
            match UdpSocket::bind(("0.0.0.0", port)) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => {
                    *LATEST.lock() = Err(format!("UDP :{port}: {e}"));
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        let Some(sock) = sock else { return };
        *LATEST.lock() = Ok(None);
        let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let spawned = std::thread::Builder::new().name(format!("st2110-tc-udp{port}")).spawn(move || {
            let mut buf = [0u8; 256];
            while !s2.load(Ordering::Relaxed) {
                if let Ok((n, _)) = sock.recv_from(&mut buf) {
                    if let Some(tc) = super::normalize_timecode(&String::from_utf8_lossy(&buf[..n])) {
                        *LATEST.lock() = Ok(Some(tc));
                    }
                }
            }
        });
        match spawned {
            Ok(_) => *l = Some(Listener { port, stop }),
            Err(e) => *LATEST.lock() = Err(format!("UDP :{port}: {e}")),
        }
    }
}

/// `HH:MM:SS` or `HH:MM:SS:FF` (`;` / `.` also accepted) → `HH:MM:SS`.
pub fn normalize_timecode(s: &str) -> Option<String> {
    let parts: Vec<&str> = s.trim().split([':', ';', '.']).collect();
    if parts.len() < 3 {
        return None;
    }
    let h: u32 = parts[0].trim().parse().ok()?;
    let m: u32 = parts[1].trim().parse().ok()?;
    let sec: u32 = parts[2].trim().parse().ok()?;
    if h > 99 || m > 59 || sec > 59 {
        return None;
    }
    Some(format!("{h:02}:{m:02}:{sec:02}"))
}

pub fn control() -> TcControl {
    CONTROL.lock().clone()
}

/// The input the timecode output plays, given its configured default.
pub fn input_or(default: u32) -> u32 {
    CONTROL.lock().input.unwrap_or(default)
}

/// The running timecode output, if any.
pub fn output() -> Option<TcOutput> {
    OUTPUT.lock().clone()
}

/// Where and how the timecode is drawn.
#[derive(Clone, Debug, PartialEq)]
pub struct TcStyle {
    /// Box anchor, 0 = left / top … 1 = right / bottom.
    pub x: f32,
    pub y: f32,
    /// Digit height in pixels.
    pub px: f32,
    /// Darkening of the box behind the digits (0 = none, 1 = black).
    pub opacity: f32,
}

impl Default for TcStyle {
    fn default() -> Self {
        TcStyle { x: 0.5, y: 0.88, px: 64.0, opacity: 0.7 }
    }
}

/// A running inserter. Dropping it stops the thread and the tap.
pub struct TcBurn {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Last timecode drawn ("HH:MM:SS:FF").
    pub timecode: Arc<Mutex<Option<String>>>,
}

impl Drop for TcBurn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        *OUTPUT.lock() = None;
    }
}

impl TcBurn {
    /// Timecode output of sender `sender`: plays input `default_input` (or
    /// the one [`set_control`] names). `fmt` is the sender's format; input
    /// frames in another format are ignored (→ black / frozen).
    pub fn start(sender: u32, default_input: u32, fmt: &VideoFormat) -> std::io::Result<(TcBurn, FrameQueue)> {
        let out = FrameQueue::default();
        let stop = Arc::new(AtomicBool::new(false));
        let timecode = Arc::new(Mutex::new(None));
        let thread = {
            let (out, stop, timecode, fmt) = (out.clone(), stop.clone(), timecode.clone(), fmt.clone());
            std::thread::Builder::new()
                .name(format!("st2110-tc{sender}"))
                .spawn(move || run(sender, default_input, out, fmt, timecode, stop))?
        };
        Ok((TcBurn { stop, thread: Some(thread), timecode }, out))
    }
}

/// Frames per second as counted in timecode (25 for 1080i50, 50 for 1080p50).
fn tc_fps(fmt: &VideoFormat) -> u64 {
    ((fmt.rate_num as f64 / fmt.rate_den as f64).round() as u64).max(1)
}

/// Frames since local midnight, from the (PTP-disciplined) system clock.
fn clock_frames(fps: u64) -> u64 {
    use chrono::Timelike;
    let now = chrono::Local::now();
    now.num_seconds_from_midnight() as u64 * fps + now.nanosecond().min(999_999_999) as u64 * fps / 1_000_000_000
}

pub(crate) fn format_tc(frames: u64, fps: u64) -> String {
    let ff = frames % fps;
    let s = frames / fps;
    format!("{:02}:{:02}:{:02}:{:02}", s / 3600 % 24, s / 60 % 60, s % 60, ff)
}

/// Counts one per frame, following the clock: a frame or two of jitter in
/// when frames arrive must not make the timecode skip or repeat.
struct TcCounter {
    fps: u64,
    last: Option<u64>,
}

impl TcCounter {
    fn next(&mut self, clock: u64) -> u64 {
        let day = 86_400 * self.fps;
        let v = match self.last {
            Some(l) => {
                let n = (l + 1) % day;
                let diff = (clock as i64 - n as i64).rem_euclid(day as i64);
                let diff = diff.min(day as i64 - diff);
                if diff > 2 { clock } else { n }
            }
            None => clock,
        };
        self.last = Some(v);
        v
    }
}

fn run(
    sender: u32,
    default_input: u32,
    out: FrameQueue,
    fmt: VideoFormat,
    timecode: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
) {
    let mut fonts = Fonts::load();
    let fps = tc_fps(&fmt);
    let mut counter = TcCounter { fps, last: None };
    let need = fmt.frame_bytes();
    let (w_pg, h) = (fmt.width as usize / 2, fmt.height as usize);
    let mut tapped: Option<(u32, FrameQueue, TapGuard)> = None;
    while !stop.load(Ordering::Relaxed) {
        let ctl = control();
        let want = ctl.input.unwrap_or(default_input);
        if tapped.as_ref().map(|t| t.0) != Some(want) {
            drop(tapped.take()); // untap the old input first
            let (q, g) = crate::tap::tap_video(want, &fmt);
            tapped = Some((want, q, g));
        }
        let Some((_, input, _)) = tapped.as_mut() else { continue };
        let Some(frame) = input.next_frame() else {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        };
        let src: &[u8] = (*frame).as_ref();
        if src.len() < need {
            continue;
        }
        let mut pic = Picture { w_pg, h, data: src[..need].to_vec() };
        // Shown as HH:MM:SS (no frames), like the DeckLink TC loop.
        let tod = format_tc(counter.next(clock_frames(fps)), fps);
        let (tc, error) = match ctl.external_udp {
            None => (Some(tod[..8].to_string()), None),
            Some(_) => match external::LATEST.lock().clone() {
                Ok(t) => (t, None),
                Err(e) => (None, Some(e)),
            },
        };
        if ctl.enabled {
            draw_tc(&mut pic, &mut fonts, tc.as_deref().unwrap_or("--:--:--"), &ctl.style);
        }
        *timecode.lock() = tc.clone();
        *OUTPUT.lock() = Some(TcOutput {
            sender,
            input: want,
            enabled: ctl.enabled,
            timecode: if ctl.enabled { tc } else { None },
            format: fmt.describe(),
            source: if ctl.external_udp.is_some() { "external" } else { "tod" },
            error,
        });
        out.push(Arc::new(pic.data) as FrameRef);
    }
}

/// Draw `tc` in a darkened box; digits on a fixed pitch so the box doesn't jitter.
fn draw_tc(pic: &mut Picture, fonts: &mut Fonts, tc: &str, st: &TcStyle) {
    let px = st.px.clamp(12.0, 300.0);
    let digit_w = fonts.mask("0", px, true).w;
    let colon_w = fonts.mask(":", px, true).w;
    let text_h = fonts.mask("0", px, true).h;
    let text_w: usize = tc.chars().map(|c| if c == ':' { colon_w } else { digit_w }).sum();
    let pad = (px * 0.25) as usize;
    let (bw, bh) = (text_w + 2 * pad, text_h + pad);
    let (w, h) = (pic.w_pg * 2, pic.h);
    if bw >= w || bh >= h {
        return;
    }
    let bx = ((w - bw) as f32 * st.x.clamp(0.0, 1.0)) as usize & !1;
    let by = ((h - bh) as f32 * st.y.clamp(0.0, 1.0)) as usize;
    pic.dim(bx / 2, by, bw / 2 + 1, bh, st.opacity);
    let mut x = bx + pad;
    for c in tc.chars() {
        let m = fonts.mask(&c.to_string(), px, true);
        let cw = if c == ':' { colon_w } else { digit_w };
        pic.draw_mask(x + (cw - m.w.min(cw)) / 2, by + pad / 2, m, WHITE);
        x += cw;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_timecode_text() {
        assert_eq!(normalize_timecode("9:05:01").as_deref(), Some("09:05:01"));
        assert_eq!(normalize_timecode("01:02:03:04\n").as_deref(), Some("01:02:03"));
        assert_eq!(normalize_timecode("10;20;30;12").as_deref(), Some("10:20:30"));
        assert_eq!(normalize_timecode("12:61:00"), None);
        assert_eq!(normalize_timecode("garbage"), None);
    }

    #[test]
    fn udp_timecode_is_picked_up() {
        let port = 39_317;
        external::listen(Some(port));
        let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        for _ in 0..50 {
            s.send_to(b"11:22:33:04", ("127.0.0.1", port)).unwrap();
            if matches!(&*external::LATEST.lock(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(external::LATEST.lock().clone(), Ok(Some("11:22:33".to_string())));
        external::listen(None);
    }

    #[test]
    fn timecode_counts_frames_and_follows_the_clock() {
        assert_eq!(format_tc(0, 25), "00:00:00:00");
        assert_eq!(format_tc(25 * 3661 + 24, 25), "01:01:01:24");
        let mut c = TcCounter { fps: 25, last: None };
        assert_eq!(c.next(100), 100);
        // Clock jitters by a frame: keep counting.
        assert_eq!(c.next(100), 101);
        assert_eq!(c.next(103), 102);
        // Clock jumped: follow it.
        assert_eq!(c.next(500), 500);
        // Midnight wrap.
        let day = 86_400 * 25;
        let mut c = TcCounter { fps: 25, last: Some(day - 1) };
        assert_eq!(c.next(0), 0);
    }

    #[test]
    fn burns_a_box_into_the_picture() {
        let fmt = crate::format::parse_fmtp(
            "sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=50; depth=10",
        )
        .unwrap();
        let mut pic = Picture { w_pg: 960, h: 1080, data: vec![0; fmt.frame_bytes()] };
        pic.fill(0, 0, 960, 1080, WHITE);
        let before = pic.data.clone();
        let mut fonts = Fonts::load();
        draw_tc(&mut pic, &mut fonts, "12:34:56:07", &TcStyle::default());
        assert_ne!(pic.data, before, "something was drawn");
        // Top-left corner untouched (box is bottom centre).
        assert_eq!(&pic.data[..100], &before[..100]);
    }
}
