//! Minimal SDP reader for ST 2110 / ST 2022-7 transport files staged over IS-05.
//!
//! Extracts, per leg: multicast group (`c=`), SSM source (`a=source-filter`),
//! destination port (`m=`), media type and RTP encoding. Legs are ordered by
//! `a=group:DUP <primary> <secondary>` when present, else by `m=` order.

use std::net::Ipv4Addr;

use crate::model::Format;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SdpLeg {
    pub multicast_ip: Option<String>,
    pub source_ip: Option<String>,
    pub destination_port: Option<u16>,
    /// `video` / `audio` (from `m=`).
    pub media: String,
    /// RTP encoding name from `a=rtpmap`, e.g. `raw`, `L24`, `smpte291`.
    pub encoding: Option<String>,
    pub mid: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSdp {
    pub legs: Vec<SdpLeg>,
}

#[derive(Debug, Clone, Default)]
struct RawMedia {
    media: String,
    port: Option<u16>,
    c: Option<String>,
    filter: Option<(String, String)>,
    encoding: Option<String>,
    mid: Option<String>,
}

pub fn parse(text: &str) -> Result<ParsedSdp, String> {
    let mut session_c: Option<String> = None;
    let mut session_filters: Vec<(String, String)> = Vec::new();
    let mut dup: Vec<String> = Vec::new();
    let mut media: Vec<RawMedia> = Vec::new();

    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if line.len() < 2 || line.as_bytes()[1] != b'=' {
            continue;
        }
        let (k, v) = (&line[..1], &line[2..]);
        match k {
            "m" => {
                let mut it = v.split_whitespace();
                let mtype = it.next().unwrap_or("").to_ascii_lowercase();
                let port = it
                    .next()
                    .and_then(|p| p.split('/').next())
                    .and_then(|p| p.parse().ok());
                media.push(RawMedia {
                    media: mtype,
                    port,
                    ..Default::default()
                });
            }
            "c" => {
                let addr = parse_c(v)?;
                match media.last_mut() {
                    Some(m) => m.c = Some(addr),
                    None => session_c = Some(addr),
                }
            }
            "a" => {
                let (name, val) = match v.split_once(':') {
                    Some((n, val)) => (n.trim(), val.trim()),
                    None => (v.trim(), ""),
                };
                match name {
                    "group" => {
                        let mut it = val.split_whitespace();
                        if it.next().is_some_and(|s| s.eq_ignore_ascii_case("DUP")) {
                            dup = it.map(str::to_string).collect();
                        }
                    }
                    "source-filter" => {
                        // incl IN IP4 <dest> <src> [<src>...]
                        let t: Vec<&str> = val.split_whitespace().collect();
                        if t.len() >= 5 && t[0].eq_ignore_ascii_case("incl") {
                            let f = (t[3].to_string(), t[4].to_string());
                            match media.last_mut() {
                                Some(m) => m.filter = Some(f),
                                None => session_filters.push(f),
                            }
                        }
                    }
                    "rtpmap" => {
                        if let Some(m) = media.last_mut() {
                            m.encoding = val
                                .split_whitespace()
                                .nth(1)
                                .and_then(|e| e.split('/').next())
                                .map(str::to_string);
                        }
                    }
                    "mid" => {
                        if let Some(m) = media.last_mut() {
                            m.mid = Some(val.to_string());
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if media.is_empty() {
        return Err("no m= line".into());
    }

    let ordered: Vec<RawMedia> = if dup.len() >= 2 {
        let by_mid: Vec<RawMedia> = dup
            .iter()
            .filter_map(|id| {
                media
                    .iter()
                    .find(|m| m.mid.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(id)))
                    .cloned()
            })
            .collect();
        if by_mid.len() == dup.len() {
            by_mid
        } else {
            media
        }
    } else {
        media
    };

    let legs = ordered
        .into_iter()
        .map(|m| {
            let c = m.c.clone().or_else(|| session_c.clone());
            let source_ip = m.filter.as_ref().map(|f| f.1.clone()).or_else(|| {
                session_filters
                    .iter()
                    .find(|f| f.0 == "*" || Some(&f.0) == c.as_ref())
                    .map(|f| f.1.clone())
            });
            let multicast_ip = c.filter(|a| a.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_multicast()));
            SdpLeg {
                multicast_ip,
                source_ip,
                destination_port: m.port,
                media: m.media,
                encoding: m.encoding,
                mid: m.mid,
            }
        })
        .collect();
    Ok(ParsedSdp { legs })
}

/// `c=IN IP4 232.1.2.3/32` → `232.1.2.3`
fn parse_c(v: &str) -> Result<String, String> {
    let t: Vec<&str> = v.split_whitespace().collect();
    if t.len() < 3 || !t[0].eq_ignore_ascii_case("IN") || !t[1].eq_ignore_ascii_case("IP4") {
        return Err(format!("unsupported c= line `{v}` (IPv4 only)"));
    }
    Ok(t[2].split('/').next().unwrap_or(t[2]).to_string())
}

/// Reject an SDP that does not carry what this receiver takes.
pub fn check_format(sdp: &ParsedSdp, format: Format) -> Result<(), String> {
    let leg = sdp.legs.first().ok_or("SDP has no media")?;
    let enc = leg.encoding.as_deref().unwrap_or("").to_ascii_lowercase();
    let ok = match format {
        Format::Video => leg.media == "video" && enc == "raw",
        Format::Audio => leg.media == "audio" && (enc == "l24" || enc == "l16"),
        Format::Data => leg.media == "video" && enc == "smpte291",
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "SDP media {}/{} does not match this {} receiver",
            leg.media,
            leg.encoding.as_deref().unwrap_or("?"),
            format.word().to_ascii_lowercase()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Same shape as a switcher output staged by TFC (documentation addresses).
    const DUP_VIDEO: &str = "v=0\r\no=- 1 1 IN IP4 192.0.2.10\r\ns=SW-OUT-10-V\r\nt=0 0\r\n\
a=group:DUP PRIMARY SECONDARY\r\n\
m=video 20009 RTP/AVP 96\r\nc=IN IP4 232.0.0.10/32\r\n\
a=ts-refclk:ptp=IEEE1588-2008:00-11-22-FF-FE-33-44-55:127\r\na=mediaclk:direct=0\r\n\
a=source-filter: incl IN IP4 232.0.0.10 192.0.2.10\r\na=rtpmap:96 raw/90000\r\n\
a=fmtp:96 width=1920; height=1080; exactframerate=50; sampling=YCbCr-4:2:2; depth=10\r\na=mid:PRIMARY\r\n\
m=video 20009 RTP/AVP 96\r\nc=IN IP4 234.0.0.10/32\r\n\
a=source-filter: incl IN IP4 234.0.0.10 198.51.100.10\r\na=rtpmap:96 raw/90000\r\na=mid:SECONDARY\r\n";

    #[test]
    fn dup_video_two_legs() {
        let p = parse(DUP_VIDEO).unwrap();
        assert_eq!(p.legs.len(), 2);
        assert_eq!(p.legs[0].multicast_ip.as_deref(), Some("232.0.0.10"));
        assert_eq!(p.legs[0].source_ip.as_deref(), Some("192.0.2.10"));
        assert_eq!(p.legs[0].destination_port, Some(20009));
        assert_eq!(p.legs[1].multicast_ip.as_deref(), Some("234.0.0.10"));
        assert_eq!(p.legs[1].source_ip.as_deref(), Some("198.51.100.10"));
        assert!(check_format(&p, Format::Video).is_ok());
        assert!(check_format(&p, Format::Audio).is_err());
    }

    #[test]
    fn dup_order_follows_group_not_m_order() {
        let swapped = "v=0\r\na=group:DUP primary secondary\r\n\
m=audio 30000 RTP/AVP 97\r\nc=IN IP4 234.0.0.1/64\r\na=rtpmap:97 L24/48000/16\r\na=mid:secondary\r\n\
m=audio 30000 RTP/AVP 97\r\nc=IN IP4 232.0.0.1/64\r\na=rtpmap:97 L24/48000/16\r\na=mid:primary\r\n";
        let p = parse(swapped).unwrap();
        assert_eq!(p.legs[0].multicast_ip.as_deref(), Some("232.0.0.1"));
        assert_eq!(p.legs[1].multicast_ip.as_deref(), Some("234.0.0.1"));
        assert!(check_format(&p, Format::Audio).is_ok());
    }

    #[test]
    fn single_leg_session_level_c_and_filter() {
        let s = "v=0\r\nc=IN IP4 239.1.1.1/32\r\na=source-filter: incl IN IP4 * 192.0.2.5\r\n\
m=video 5000 RTP/AVP 100\r\na=rtpmap:100 smpte291/90000\r\n";
        let p = parse(s).unwrap();
        assert_eq!(p.legs.len(), 1);
        assert_eq!(p.legs[0].multicast_ip.as_deref(), Some("239.1.1.1"));
        assert_eq!(p.legs[0].source_ip.as_deref(), Some("192.0.2.5"));
        assert!(check_format(&p, Format::Data).is_ok());
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse("v=0\r\n").is_err());
        assert!(parse("m=video 1 RTP/AVP 96\r\nc=IN IP6 ::1\r\n").is_err());
    }
}
