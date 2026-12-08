//! Senders: IS-04 sender/flow/source resources and IS-05 sender state
//! (staged/active transport parameters, transport file). Like a DeckLink IP
//! output, each configured sender device has a video and an audio sender,
//! both ST 2022-7 (one leg per interface).

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use roc_config::NmosSender;

use crate::is05::{Activation, PatchError};
use crate::model::Format;

/// RTP source port when left on `auto` (what DeckLink senders use).
pub const SOURCE_PORT: u16 = 5004;

/// Video senders send 10-bit 4:2:2, BT.709 SDR, in a [`VideoMode`].
pub const VIDEO_DEPTH: u32 = 10;
pub const VIDEO_PT: u8 = 96;
pub const AUDIO_PT: u8 = 97;

/// Raster and rate of a video sender (1080p50 unless set otherwise).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoMode {
    pub width: u32,
    pub height: u32,
    /// Frame rate (frames, not fields, when interlaced).
    pub rate_num: u32,
    pub rate_den: u32,
    pub interlaced: bool,
}

impl Default for VideoMode {
    fn default() -> Self {
        VideoMode { width: 1920, height: 1080, rate_num: 50, rate_den: 1, interlaced: false }
    }
}

impl VideoMode {
    /// `1080p50`, `1080i50`, `1080p25`, `720p50`, `1080p5994`, `1080i5994`,
    /// `1080p2997`, `720p5994`, `1080p60`, `1080i60`.
    pub fn parse(name: &str) -> Option<VideoMode> {
        let n = name.trim().to_ascii_lowercase();
        let (h, rest, interlaced) = if let Some(r) = n.strip_prefix("1080i") {
            (1080, r, true)
        } else if let Some(r) = n.strip_prefix("1080p") {
            (1080, r, false)
        } else if let Some(r) = n.strip_prefix("720p") {
            (720, r, false)
        } else {
            return None;
        };
        // Interlaced names give the field rate; the mode keeps the frame rate.
        let (num, den) = match rest {
            "50" => (50, 1),
            "25" => (25, 1),
            "60" => (60, 1),
            "30" => (30, 1),
            "5994" | "59.94" => (60000, 1001),
            "2997" | "29.97" => (30000, 1001),
            _ => return None,
        };
        let (num, den) = if interlaced {
            if (num, den) == (50, 1) {
                (25, 1)
            } else if (num, den) == (60000, 1001) {
                (30000, 1001)
            } else if (num, den) == (60, 1) {
                (30, 1)
            } else {
                return None;
            }
        } else {
            (num, den)
        };
        let width = if h == 720 { 1280 } else { 1920 };
        Some(VideoMode { width, height: h, rate_num: num, rate_den: den, interlaced })
    }

    /// Short name: `1080i50`, `1080p5994`, …
    pub fn name(&self) -> String {
        let field_or_frame = if self.interlaced { 2 } else { 1 };
        let r = match (self.rate_num * field_or_frame, self.rate_den) {
            (n, 1) => n.to_string(),
            (n, 1001) => format!("{}", n * 100 / 1001),
            (n, d) => format!("{n}/{d}"),
        };
        format!("{}{}{}", self.height, if self.interlaced { "i" } else { "p" }, r)
    }

    fn rate(&self) -> String {
        if self.rate_den == 1 { self.rate_num.to_string() } else { format!("{}/{}", self.rate_num, self.rate_den) }
    }
}

#[derive(Clone, Debug)]
pub struct SenderDef {
    pub id: String,
    pub flow_id: String,
    pub source_id: String,
    pub device_index: u32,
    pub device_id: String,
    pub format: Format,
    pub label: String,
    pub description: String,
    pub tags: Value,
    pub cfg: NmosSender,
    /// Current video mode (video senders).
    pub video: VideoMode,
}

impl SenderDef {
    pub fn default_group(&self, leg: usize) -> Option<&str> {
        let groups = match self.format {
            Format::Audio => &self.cfg.audio_multicast,
            _ => &self.cfg.video_multicast,
        };
        groups.get(leg).map(String::as_str)
    }

    pub fn default_port(&self) -> u16 {
        match self.format {
            Format::Audio => self.cfg.audio_port,
            _ => self.cfg.video_port,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SenderLeg {
    /// Leg IP or `"auto"`.
    pub source_ip: Value,
    /// Group or `"auto"`.
    pub destination_ip: Value,
    pub source_port: Value,
    pub destination_port: Value,
    pub rtp_enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SenderConn {
    pub activation: Activation,
    pub master_enable: bool,
    pub receiver_id: Option<String>,
    pub transport_params: Vec<SenderLeg>,
}

impl SenderConn {
    pub fn default_staged(legs: usize, enabled: bool) -> Self {
        SenderConn {
            activation: Activation::default(),
            master_enable: enabled,
            receiver_id: None,
            transport_params: (0..legs)
                .map(|_| SenderLeg {
                    source_ip: json!("auto"),
                    destination_ip: json!("auto"),
                    source_port: json!("auto"),
                    destination_port: json!("auto"),
                    rtp_enabled: true,
                })
                .collect(),
        }
    }

    /// Leg `i` once resolved: (source, group, source port, destination port), if enabled.
    pub fn leg(&self, i: usize) -> Option<(Ipv4Addr, Ipv4Addr, u16, u16)> {
        let l = self.transport_params.get(i)?;
        if !l.rtp_enabled {
            return None;
        }
        Some((
            l.source_ip.as_str()?.parse().ok()?,
            l.destination_ip.as_str()?.parse().ok()?,
            l.source_port.as_u64()? as u16,
            l.destination_port.as_u64()? as u16,
        ))
    }
}

/// Staged → active: replace every `auto` with the concrete value.
pub fn resolve(staged: &SenderConn, def: &SenderDef, legs: &[String]) -> SenderConn {
    let mut a = staged.clone();
    for (i, leg) in a.transport_params.iter_mut().enumerate() {
        if leg.source_ip == json!("auto") {
            leg.source_ip = json!(legs.get(i).cloned().unwrap_or_default());
        }
        if leg.destination_ip == json!("auto") {
            leg.destination_ip = match def.default_group(i) {
                Some(g) => json!(g),
                None => Value::Null,
            };
            if leg.destination_ip.is_null() {
                leg.rtp_enabled = false;
            }
        }
        if leg.source_port == json!("auto") {
            leg.source_port = json!(SOURCE_PORT);
        }
        if leg.destination_port == json!("auto") {
            leg.destination_port = json!(def.default_port());
        }
    }
    a
}

fn bad(msg: impl Into<String>) -> PatchError {
    PatchError { code: 400, msg: msg.into() }
}

fn port_value(v: &Value, what: &str) -> Result<Value, PatchError> {
    match v {
        Value::String(s) if s == "auto" => Ok(v.clone()),
        Value::Number(n) if n.as_u64().is_some_and(|x| (1..=65535).contains(&x)) => Ok(v.clone()),
        _ => Err(bad(format!("{what} must be 1..65535 or \"auto\""))),
    }
}

/// Apply an IS-05 sender PATCH body to `staged`; returns the requested activation.
pub fn apply_patch(staged: &mut SenderConn, body: &Value, legs: &[String]) -> Result<Option<Activation>, PatchError> {
    let obj = body.as_object().ok_or_else(|| bad("body must be a JSON object"))?;
    for k in obj.keys() {
        if !matches!(k.as_str(), "receiver_id" | "master_enable" | "activation" | "transport_params") {
            return Err(bad(format!("unknown property `{k}`")));
        }
    }
    if let Some(v) = obj.get("receiver_id") {
        staged.receiver_id = match v {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            _ => return Err(bad("receiver_id must be a string or null")),
        };
    }
    if let Some(v) = obj.get("master_enable") {
        staged.master_enable = v.as_bool().ok_or_else(|| bad("master_enable must be a boolean"))?;
    }
    if let Some(tp) = obj.get("transport_params") {
        let arr = tp.as_array().ok_or_else(|| bad("transport_params must be an array"))?;
        if arr.len() > legs.len() {
            return Err(bad(format!("transport_params has {} entries; this sender has {} legs", arr.len(), legs.len())));
        }
        for (i, p) in arr.iter().enumerate() {
            let po = p.as_object().ok_or_else(|| bad("transport_params entries must be objects"))?;
            let leg = &mut staged.transport_params[i];
            for (k, v) in po {
                match k.as_str() {
                    "source_ip" => match v {
                        Value::String(s) if s == "auto" || *s == legs[i] => leg.source_ip = v.clone(),
                        _ => return Err(bad(format!("source_ip for leg {i} must be \"auto\" or {}", legs[i]))),
                    },
                    "destination_ip" => match v {
                        Value::String(s) if s == "auto" => leg.destination_ip = v.clone(),
                        Value::String(s) if s.parse::<Ipv4Addr>().is_ok_and(|a| a.is_multicast()) => {
                            leg.destination_ip = v.clone()
                        }
                        _ => return Err(bad("destination_ip must be an IPv4 multicast address or \"auto\"")),
                    },
                    "source_port" => leg.source_port = port_value(v, "source_port")?,
                    "destination_port" => leg.destination_port = port_value(v, "destination_port")?,
                    "rtp_enabled" => leg.rtp_enabled = v.as_bool().ok_or_else(|| bad("rtp_enabled must be a boolean"))?,
                    other => return Err(bad(format!("unknown transport parameter `{other}`"))),
                }
            }
        }
    }
    crate::is05::parse_activation(obj.get("activation"))
}

/// IS-05 constraints: `source_ip` pinned to the leg's interface.
pub fn constraints_json(legs: &[String]) -> Value {
    Value::Array(
        legs.iter()
            .map(|ip| {
                json!({
                    "source_ip": {"enum": [ip]},
                    "destination_ip": {},
                    "source_port": {},
                    "destination_port": {},
                    "rtp_enabled": {},
                })
            })
            .collect(),
    )
}

/// Stable 32-bit number from a resource id (SDP session id, RTP SSRC).
pub fn id_hash(id: &str) -> u32 {
    id.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193))
}

/// Media description of one leg (`m=` section).
fn media_section(def: &SenderDef, leg: (Ipv4Addr, Ipv4Addr, u16, u16), refclk: &str, mid: Option<&str>, channels: u16) -> String {
    let (src, group, _sport, dport) = leg;
    let mut s = String::new();
    match def.format {
        Format::Audio => {
            s += &format!("m=audio {dport} RTP/AVP {AUDIO_PT}\r\n");
            s += &format!("c=IN IP4 {group}/64\r\n");
            s += &format!("a=source-filter: incl IN IP4 {group} {src}\r\n");
            s += &format!("a=rtpmap:{AUDIO_PT} L24/48000/{channels}\r\n");
            // Stereo pairs (ST), plus a mono (M) for an odd last channel.
            let mut order = vec!["ST"; channels as usize / 2];
            if channels % 2 == 1 {
                order.push("M");
            }
            let order = order.join(",");
            s += &format!("a=fmtp:{AUDIO_PT} channel-order=SMPTE2110.({order})\r\n");
            s += "a=ptime:0.125\r\na=maxptime:0.125\r\n";
        }
        _ => {
            let v = def.video;
            let rate = v.rate();
            let interlace = if v.interlaced { "interlace; " } else { "" };
            s += &format!("m=video {dport} RTP/AVP {VIDEO_PT}\r\n");
            s += &format!("c=IN IP4 {group}/64\r\n");
            s += &format!("a=source-filter: incl IN IP4 {group} {src}\r\n");
            s += &format!("a=rtpmap:{VIDEO_PT} raw/90000\r\n");
            s += &format!(
                "a=fmtp:{VIDEO_PT} sampling=YCbCr-4:2:2; width={}; height={}; exactframerate={rate}; {interlace}\
depth={VIDEO_DEPTH}; TCS=SDR; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN; \r\n",
                v.width,
                v.height
            );
        }
    }
    s += &format!("a=ts-refclk:{refclk}\r\na=mediaclk:direct=0\r\n");
    if let Some(m) = mid {
        s += &format!("a=mid:{m}\r\n");
    }
    s
}

/// The sender's transport file for its active parameters.
///
/// `ts-refclk` is `ptp=IEEE1588-2008:traceable` when the grandmaster says its
/// time is traceable (ST 2110-10 8.2), otherwise the grandmaster id and domain.
pub fn sdp(def: &SenderDef, active: &SenderConn, version: &str, gmid: Option<&str>, traceable: bool, domain: u8) -> String {
    let legs: Vec<_> = (0..active.transport_params.len()).filter_map(|i| active.leg(i)).collect();
    let refclk = match gmid {
        Some(g) if !traceable => format!("ptp=IEEE1588-2008:{}:{domain}", g.to_ascii_uppercase()),
        _ => "ptp=IEEE1588-2008:traceable".into(),
    };
    let origin = legs.first().map(|l| l.0.to_string()).unwrap_or_else(|| "0.0.0.0".into());
    let sess_version: u64 = version.split(':').next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut s = format!(
        "v=0\r\no=- {} {sess_version} IN IP4 {origin}\r\ns={}\r\nt=0 0\r\n",
        id_hash(&def.id),
        def.description
    );
    let dup = legs.len() > 1;
    if dup {
        s += "a=group:DUP primary secondary\r\n";
    }
    for (i, leg) in legs.iter().enumerate() {
        let mid = dup.then_some(if i == 0 { "primary" } else { "secondary" });
        s += &media_section(def, *leg, &refclk, mid, def.cfg.audio_channels);
    }
    s
}

/// IS-04 flow for this sender.
pub fn flow_json(def: &SenderDef, version: &str) -> Value {
    let mut f = json!({
        "id": def.flow_id,
        "version": version,
        "label": def.label,
        "description": def.description,
        "tags": {},
        "source_id": def.source_id,
        "device_id": def.device_id,
        "parents": [],
        "format": def.format.urn(),
    });
    let o = f.as_object_mut().expect("object");
    match def.format {
        Format::Audio => {
            o.insert("media_type".into(), json!("audio/L24"));
            o.insert("sample_rate".into(), json!({"numerator": 48000, "denominator": 1}));
            o.insert("bit_depth".into(), json!(24));
        }
        _ => {
            let v = def.video;
            let (w, h) = (v.width, v.height);
            o.insert("media_type".into(), json!("video/raw"));
            o.insert("grain_rate".into(), json!({"numerator": v.rate_num, "denominator": v.rate_den}));
            o.insert("frame_width".into(), json!(w));
            o.insert("frame_height".into(), json!(h));
            o.insert("interlace_mode".into(), json!(if v.interlaced { "interlaced_tff" } else { "progressive" }));
            o.insert("colorspace".into(), json!("BT709"));
            o.insert("transfer_characteristic".into(), json!("SDR"));
            o.insert(
                "components".into(),
                json!([
                    {"name": "Y", "width": w, "height": h, "bit_depth": VIDEO_DEPTH},
                    {"name": "Cb", "width": w / 2, "height": h, "bit_depth": VIDEO_DEPTH},
                    {"name": "Cr", "width": w / 2, "height": h, "bit_depth": VIDEO_DEPTH},
                ]),
            );
        }
    }
    f
}

/// IS-04 source for this sender.
pub fn source_json(def: &SenderDef, version: &str) -> Value {
    let mut s = json!({
        "id": def.source_id,
        "version": version,
        "label": def.label,
        "description": def.description,
        "tags": {},
        "caps": {},
        "device_id": def.device_id,
        "parents": [],
        "clock_name": "clk01",
        "format": def.format.urn(),
    });
    let o = s.as_object_mut().expect("object");
    match def.format {
        Format::Audio => {
            let ch: Vec<Value> = (1..=def.cfg.audio_channels).map(|c| json!({"label": format!("Channel {c}")})).collect();
            o.insert("channels".into(), Value::Array(ch));
        }
        _ => {
            o.insert("grain_rate".into(), json!({"numerator": def.video.rate_num, "denominator": def.video.rate_den}));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(format: Format) -> SenderDef {
        SenderDef {
            id: "sender-1".into(),
            flow_id: "flow-1".into(),
            source_id: "source-1".into(),
            device_index: 1,
            device_id: "device-1".into(),
            format,
            label: "DeckLink IP 100G (1)".into(),
            description: "DeckLink IP 100G (1): Video".into(),
            tags: json!({}),
            cfg: NmosSender {
                device: 1,
                source: "test".into(),
                ident: None,
                video_multicast: vec!["239.0.0.101".into(), "239.1.0.101".into()],
                video_port: 20000,
                audio_multicast: vec!["239.0.1.101".into(), "239.1.1.101".into()],
                audio_port: 30000,
                audio_channels: 16,
                video_format: None,
                enabled: true,
            },
            video: VideoMode::default(),
        }
    }

    fn legs() -> Vec<String> {
        vec!["192.0.2.42".into(), "198.51.100.42".into()]
    }

    #[test]
    fn auto_resolves_to_configured_defaults() {
        let d = def(Format::Video);
        let a = resolve(&SenderConn::default_staged(2, true), &d, &legs());
        assert_eq!(a.leg(0), Some(("192.0.2.42".parse().unwrap(), "239.0.0.101".parse().unwrap(), 5004, 20000)));
        assert_eq!(a.leg(1).unwrap().1, "239.1.0.101".parse::<Ipv4Addr>().unwrap());
        let au = resolve(&SenderConn::default_staged(2, true), &def(Format::Audio), &legs());
        assert_eq!(au.leg(1).unwrap().3, 30000);
    }

    #[test]
    fn sdp_is_2022_7_and_parses_back() {
        let d = def(Format::Video);
        let a = resolve(&SenderConn::default_staged(2, true), &d, &legs());
        let text = sdp(&d, &a, "1765000000:0", Some("ec-46-70-ff-fe-0d-01-1f"), false, 127);
        assert!(text.contains("a=group:DUP primary secondary"));
        assert!(text.contains("a=ts-refclk:ptp=IEEE1588-2008:EC-46-70-FF-FE-0D-01-1F:127"));
        let p = crate::sdp::parse(&text).unwrap();
        assert_eq!(p.legs.len(), 2);
        assert_eq!(p.legs[0].multicast_ip.as_deref(), Some("239.0.0.101"));
        assert_eq!(p.legs[0].source_ip.as_deref(), Some("192.0.2.42"));
        assert_eq!(p.legs[1].multicast_ip.as_deref(), Some("239.1.0.101"));
        assert!(crate::sdp::check_format(&p, Format::Video).is_ok());

        let da = def(Format::Audio);
        let aa = resolve(&SenderConn::default_staged(2, true), &da, &legs());
        let at = sdp(&da, &aa, "1:0", None, false, 127);
        assert!(at.contains("L24/48000/16") && at.contains("SMPTE2110.(ST,ST,ST,ST,ST,ST,ST,ST)"));
        assert!(crate::sdp::check_format(&crate::sdp::parse(&at).unwrap(), Format::Audio).is_ok());
    }

    #[test]
    fn video_mode_names() {
        let i = VideoMode::parse("1080i50").unwrap();
        assert_eq!((i.rate_num, i.rate_den, i.interlaced), (25, 1, true));
        assert_eq!(i.name(), "1080i50");
        assert_eq!(VideoMode::parse("1080p50").unwrap(), VideoMode::default());
        assert_eq!(VideoMode::parse("1080p5994").unwrap().name(), "1080p5994");
        assert_eq!(VideoMode::parse("1080i5994").unwrap().name(), "1080i5994");
        assert_eq!(VideoMode::parse("720p50").unwrap().width, 1280);
        assert!(VideoMode::parse("1080i25").is_none());
        assert!(VideoMode::parse("4k").is_none());
    }

    #[test]
    fn interlaced_mode_and_traceable_clock_in_sdp_and_flow() {
        let mut d = def(Format::Video);
        d.video = VideoMode { width: 1920, height: 1080, rate_num: 25, rate_den: 1, interlaced: true };
        let a = resolve(&SenderConn::default_staged(2, true), &d, &legs());
        let text = sdp(&d, &a, "1:0", Some("ec-46-70-ff-fe-0d-01-1f"), true, 127);
        assert!(text.contains("exactframerate=25; interlace; depth=10"), "{text}");
        assert!(text.contains("a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n"), "{text}");
        assert!(!text.contains("EC-46-70"), "traceable replaces the gmid form");
        let f = flow_json(&d, "1:0");
        assert_eq!(f["interlace_mode"], "interlaced_tff");
        assert_eq!(f["grain_rate"]["numerator"], 25);
    }

    #[test]
    fn one_leg_off_gives_single_leg_sdp() {
        let d = def(Format::Video);
        let mut s = SenderConn::default_staged(2, true);
        apply_patch(&mut s, &json!({"transport_params": [{}, {"rtp_enabled": false}]}), &legs()).unwrap();
        let a = resolve(&s, &d, &legs());
        let text = sdp(&d, &a, "1:0", None, false, 127);
        assert!(!text.contains("group:DUP"));
        assert_eq!(text.matches("m=video").count(), 1);
    }

    #[test]
    fn patch_validates() {
        let mut s = SenderConn::default_staged(2, true);
        let ok = json!({
            "master_enable": false,
            "transport_params": [{"destination_ip": "239.9.9.9", "destination_port": 5000}, {"source_ip": "198.51.100.42"}],
            "activation": {"mode": "activate_immediate"},
        });
        let act = apply_patch(&mut s, &ok, &legs()).unwrap().unwrap();
        assert_eq!(act.mode.as_deref(), Some("activate_immediate"));
        assert!(!s.master_enable);
        assert_eq!(s.transport_params[0].destination_ip, json!("239.9.9.9"));
        for b in [
            json!({"transport_params": [{"source_ip": "10.0.0.1"}]}),
            json!({"transport_params": [{"destination_ip": "192.0.2.1"}]}),
            json!({"transport_params": [{"destination_port": 0}]}),
            json!({"sender_id": null}),
        ] {
            let mut s = SenderConn::default_staged(2, true);
            assert_eq!(apply_patch(&mut s, &b, &legs()).unwrap_err().code, 400, "{b}");
        }
    }
}
