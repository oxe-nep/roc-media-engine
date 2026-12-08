//! NMOS timestamps: `"<seconds>:<nanoseconds>"` in TAI.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// TAI − UTC (unchanged since 2017-01-01).
const TAI_UTC_OFFSET_S: u64 = 37;

pub fn now() -> (u64, u32) {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs() + TAI_UTC_OFFSET_S, d.subsec_nanos())
}

pub fn fmt((s, n): (u64, u32)) -> String {
    format!("{s}:{n}")
}

pub fn now_str() -> String {
    fmt(now())
}

pub fn parse(s: &str) -> Option<(u64, u32)> {
    let (a, b) = s.split_once(':')?;
    let n: u32 = b.parse().ok()?;
    if n >= 1_000_000_000 {
        return None;
    }
    Some((a.parse().ok()?, n))
}

pub fn add((s, n): (u64, u32), (ds, dn): (u64, u32)) -> (u64, u32) {
    let total = n as u64 + dn as u64;
    (s + ds + total / 1_000_000_000, (total % 1_000_000_000) as u32)
}

/// Time from now until `target` (zero if already past).
pub fn until(target: (u64, u32)) -> Duration {
    let (ns, nn) = now();
    let t = Duration::new(target.0, target.1);
    let n = Duration::new(ns, nn);
    t.saturating_sub(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_add() {
        assert_eq!(parse("10:5"), Some((10, 5)));
        assert_eq!(parse("10:1000000000"), None);
        assert_eq!(parse("x:1"), None);
        assert_eq!(add((1, 900_000_000), (2, 200_000_000)), (4, 100_000_000));
    }
}
