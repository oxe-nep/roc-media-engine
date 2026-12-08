//! ST 2110 receivers as channel inputs.
//!
//! A channel whose `device` is `ST 2110 (N)` takes video from NMOS receiver N
//! instead of a DeckLink: the receive path (roc-st2110) publishes each frame to
//! `intervideosink channel=st2110-rxN` and reports format + liveness here; the
//! capture graph reads it with `intervideosrc`. This registry stands in for the
//! DeckLink card status, so the existing format-follow logic (relaunch when the
//! wire format changes) works unchanged.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::CardStatus;

/// What the receive path last reported for one receiver.
#[derive(Debug, Clone)]
pub struct St2110Input {
    /// Capture mode name for the format on the wire (`1080p50`, `1080i50`, …).
    pub mode: Option<&'static str>,
    /// GStreamer raw format of the frames (`UYVP` 10-bit, `UYVY` 8-bit).
    pub gst_format: &'static str,
    pub width: u32,
    pub height: u32,
    pub rate_num: u32,
    pub rate_den: u32,
    /// Frames arrived since the previous report.
    pub receiving: bool,
    pub updated: Instant,
}

/// Reports older than this count as "not receiving" (receive thread gone).
const STALE: Duration = Duration::from_secs(2);

fn registry() -> &'static Mutex<BTreeMap<u32, St2110Input>> {
    static R: OnceLock<Mutex<BTreeMap<u32, St2110Input>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Receive path → registry. `None` removes the receiver (route cleared).
pub fn publish_st2110_input(n: u32, input: Option<St2110Input>) {
    let mut r = registry().lock();
    match input {
        Some(i) => {
            r.insert(n, i);
        }
        None => {
            r.remove(&n);
        }
    }
}

pub fn st2110_input(n: u32) -> Option<St2110Input> {
    let mut i = registry().lock().get(&n).cloned()?;
    if i.updated.elapsed() > STALE {
        i.receiving = false;
    }
    Some(i)
}

/// `ST 2110 (1)`, `st2110:1`, `ST2110 1` → receiver number 1. `None` for
/// anything else (DeckLink devices).
pub fn st2110_input_number(device: &str) -> Option<u32> {
    let compact: String = device.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
    let rest = compact.strip_prefix("st2110")?;
    let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
    let rest_ok = rest.chars().all(|c| c.is_ascii_digit() || matches!(c, '(' | ')' | ':' | '-' | '_'));
    if !rest_ok {
        return None;
    }
    digits.parse::<u32>().ok().filter(|n| *n >= 1)
}

pub fn is_st2110_device(device: &str) -> bool {
    st2110_input_number(device).is_some()
}

/// Card-status view of an ST 2110 input (always `Some` for ST 2110 devices, so
/// the DeckLink probe paths never run for them).
pub fn st2110_card_status(n: u32) -> CardStatus {
    match st2110_input(n) {
        Some(i) => CardStatus { locked: i.receiving, detected_mode: i.mode, current_mode: None },
        None => CardStatus { locked: false, detected_mode: None, current_mode: None },
    }
}

/// `intervideosink`/`intervideosrc` channel name for receiver `n`.
pub fn st2110_inter_channel(n: u32) -> String {
    format!("st2110-rx{n}")
}

/// `interaudiosink`/`interaudiosrc` channel name for receiver `n`'s audio.
pub fn st2110_audio_channel(n: u32) -> String {
    format!("st2110-rx{n}-audio")
}

/// Audio handed from the receive path to the capture graph: the first 8
/// channels of the 2110-30 stream as S32LE 48 kHz (both sides use exactly
/// these caps, so `interaudiosrc` never renegotiates).
pub const ST2110_AUDIO_CAPS: &str =
    "audio/x-raw,format=S32LE,channels=8,rate=48000,layout=interleaved,channel-mask=(bitmask)0x0";

/// Geometry + rate for a capture mode name: (width, height, rate_num, rate_den,
/// interlaced). Rate is frames per second (1080i50 → 25/1).
pub fn mode_geometry(mode: &str) -> Option<(u32, u32, u32, u32, bool)> {
    let m = mode.trim().to_ascii_lowercase();
    let pos = m.find(['p', 'i'])?;
    let (lines, rest) = m.split_at(pos);
    let interlaced = rest.starts_with('i');
    let (w, h) = match lines {
        "2160" => (3840, 2160),
        "1080" => (1920, 1080),
        "720" => (1280, 720),
        "576" => (720, 576),
        "486" => (720, 486),
        _ => return None,
    };
    let (num, den) = match &rest[1..] {
        "2398" => (24000, 1001),
        "2997" => (30000, 1001),
        "5994" => (60000, 1001),
        r => (r.parse::<u32>().ok()?, 1),
    };
    // Interlaced mode names count fields; caps count frames.
    let (num, den) = if interlaced { (num, den * 2) } else { (num, den) };
    let g = gcd(num, den);
    Some((w, h, num / g, den / g, interlaced))
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names() {
        assert_eq!(st2110_input_number("ST 2110 (1)"), Some(1));
        assert_eq!(st2110_input_number("st2110:8"), Some(8));
        assert_eq!(st2110_input_number("ST2110 3"), Some(3));
        assert_eq!(st2110_input_number("DeckLink IP 100G (1)"), None);
        assert_eq!(st2110_input_number("ST 2110 (0)"), None);
        assert_eq!(st2110_input_number("st2110 foo 1"), None);
    }

    #[test]
    fn geometry() {
        assert_eq!(mode_geometry("1080p50"), Some((1920, 1080, 50, 1, false)));
        assert_eq!(mode_geometry("1080i50"), Some((1920, 1080, 25, 1, true)));
        assert_eq!(mode_geometry("1080i5994"), Some((1920, 1080, 30000, 1001, true)));
        assert_eq!(mode_geometry("1080p2997"), Some((1920, 1080, 30000, 1001, false)));
        assert_eq!(mode_geometry("720p50"), Some((1280, 720, 50, 1, false)));
        assert_eq!(mode_geometry("auto"), None);
    }

    #[test]
    fn registry_round_trip_and_staleness() {
        let n = 31;
        assert!(!st2110_card_status(n).locked);
        let i = St2110Input {
            mode: Some("1080p50"),
            gst_format: "UYVP",
            width: 1920,
            height: 1080,
            rate_num: 50,
            rate_den: 1,
            receiving: true,
            updated: Instant::now(),
        };
        publish_st2110_input(n, Some(i.clone()));
        let st = st2110_card_status(n);
        assert!(st.locked);
        assert_eq!(st.detected_mode, Some("1080p50"));
        publish_st2110_input(n, Some(St2110Input { updated: Instant::now() - STALE * 2, ..i }));
        assert!(!st2110_card_status(n).locked);
        publish_st2110_input(n, None);
        assert!(st2110_input(n).is_none());
    }
}
