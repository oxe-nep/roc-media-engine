//! RTP media time → channel-graph timestamps.
//!
//! ST 2110-10 senders derive RTP timestamps from PTP (TAI): ts = TAI × rate
//! mod 2^32. With the host clock locked to the same PTP (chrony on the PHC),
//! "how long ago was this frame/sample captured" is `now_TAI - ts`. Giving each
//! video frame and audio chunk the timestamp
//!
//!   PTS = running_time_now - age + LATENCY
//!
//! puts every essence on the sender's own timeline, so A/V sync in the channel
//! equals sync on the wire no matter how long each took to arrive and be
//! assembled. LATENCY is the same for all essences and only has to cover the
//! slowest arrival (one video frame plus network/merge delay).

use std::time::{SystemTime, UNIX_EPOCH};

/// Fixed presentation delay for all essences, ns. Covers a 24p frame (42 ms),
/// an incomplete frame released one frame late, and leg skew.
pub const LATENCY_NS: i64 = 100_000_000;

/// TAI - UTC (seconds); unchanged since 2017.
const TAI_UTC_S: u128 = 37;

/// Ages outside this range mean the source is not PTP-aligned (or our clock
/// is not): the caller falls back to arrival time.
const AGE_MIN_NS: i64 = -50_000_000;
const AGE_MAX_NS: i64 = 2_000_000_000;

/// TAI now, ns since 1970 (host clock locked to PTP).
pub fn tai_now_ns() -> Option<u128> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    Some(now.as_nanos() + TAI_UTC_S * 1_000_000_000)
}

/// Media clock ticks (mod 2^32) at TAI `tai_ns`.
fn ticks_at(tai_ns: u128, rate: u32) -> u32 {
    (tai_ns * rate as u128 / 1_000_000_000) as u32
}

/// How long ago (ns) the sample with RTP timestamp `rtp_ts` was captured, or
/// `None` if that is implausible (source not PTP-aligned).
pub fn media_age_ns(rtp_ts: u32, rate: u32) -> Option<i64> {
    age_at(tai_now_ns()?, rtp_ts, rate)
}

fn age_at(tai_ns: u128, rtp_ts: u32, rate: u32) -> Option<i64> {
    if rate == 0 {
        return None;
    }
    let d = ticks_at(tai_ns, rate).wrapping_sub(rtp_ts) as i32 as i64;
    let age = d * 1_000_000_000 / rate as i64;
    (AGE_MIN_NS..=AGE_MAX_NS).contains(&age).then_some(age)
}

/// Timestamp for a unit captured `age` ago, given the graph's running time now.
pub fn pts_ns(running_now_ns: u64, age_ns: Option<i64>) -> u64 {
    let age = age_ns.unwrap_or(0);
    (running_now_ns as i64 - age + LATENCY_NS).max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_from_ptp_timestamps() {
        let tai: u128 = 1_765_000_000_123_456_789;
        let now_ticks = ticks_at(tai, 90_000);
        assert_eq!(age_at(tai, now_ticks, 90_000).map(|a| a / 1_000_000), Some(0));
        // 1800 ticks @ 90 kHz = 20 ms ago
        let a = age_at(tai, now_ticks.wrapping_sub(1800), 90_000).unwrap();
        assert!((19_990_000..=20_010_000).contains(&a), "{a}");
        // 480 samples @ 48 kHz = 10 ms ago, across the 2^32 wrap
        let t48 = ticks_at(tai, 48_000);
        let a = age_at(tai, t48.wrapping_sub(480), 48_000).unwrap();
        assert!((9_990_000..=10_010_000).contains(&a), "{a}");
    }

    #[test]
    fn implausible_age_is_rejected() {
        let tai: u128 = 1_765_000_000_000_000_000;
        let t = ticks_at(tai, 90_000);
        assert!(age_at(tai, t.wrapping_sub(90_000 * 10), 90_000).is_none(), "10 s old");
        assert!(age_at(tai, t.wrapping_add(90_000), 90_000).is_none(), "1 s in the future");
    }

    #[test]
    fn video_and_audio_of_same_instant_get_same_pts() {
        let tai: u128 = 1_765_000_000_500_000_000;
        // Same capture instant, video arrives 25 ms after capture, audio 8 ms after.
        let capture = tai;
        let v_ts = ticks_at(capture, 90_000);
        let a_ts = ticks_at(capture, 48_000);
        let running_v = 10_000_000_000u64 + 25_000_000;
        let running_a = 10_000_000_000u64 + 8_000_000;
        let pv = pts_ns(running_v, age_at(tai + 25_000_000, v_ts, 90_000));
        let pa = pts_ns(running_a, age_at(tai + 8_000_000, a_ts, 48_000));
        assert!((pv as i64 - pa as i64).abs() < 50_000, "{pv} vs {pa}");
    }
}
