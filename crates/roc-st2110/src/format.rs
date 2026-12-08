//! ST 2110-20 video format from the SDP's `a=fmtp` line.

use serde::Serialize;

/// Supported uncompressed video: YCbCr 4:2:2, 8 or 10 bit. In both cases the
/// 2110-20 pgroup layout is byte-identical to a GStreamer format (UYVY / UYVP),
/// so depacketizing is a plain copy.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    /// Frame rate (frames, not fields, for interlaced).
    pub rate_num: u32,
    pub rate_den: u32,
    pub interlaced: bool,
    pub depth: u8,
    pub colorimetry: String,
    pub tcs: String,
}

impl VideoFormat {
    /// Same raster, rate, scan and depth (the frame bytes are laid out the
    /// same); colorimetry and transfer labels may differ.
    pub fn same_raster(&self, o: &VideoFormat) -> bool {
        (self.width, self.height, self.rate_num, self.rate_den, self.interlaced, self.depth)
            == (o.width, o.height, o.rate_num, o.rate_den, o.interlaced, o.depth)
    }

    /// (bytes, pixels) per pgroup.
    pub fn pgroup(&self) -> (usize, usize) {
        match self.depth {
            8 => (4, 2),
            _ => (5, 2),
        }
    }

    /// Payload bytes of one full line.
    pub fn line_bytes(&self) -> usize {
        let (b, p) = self.pgroup();
        self.width as usize * b / p
    }

    /// GStreamer row stride (rows are 4-byte aligned).
    pub fn stride(&self) -> usize {
        (self.line_bytes() + 3) & !3
    }

    pub fn frame_bytes(&self) -> usize {
        self.stride() * self.height as usize
    }

    /// Payload bytes needed for a complete frame (both fields if interlaced).
    pub fn payload_bytes(&self) -> usize {
        self.line_bytes() * self.height as usize
    }

    /// Exact GStreamer caps of the assembled frames.
    pub fn caps(&self) -> String {
        let interlace = if self.interlaced {
            "interlace-mode=interleaved,field-order=top-field-first"
        } else {
            "interlace-mode=progressive"
        };
        let colorimetry = match self.colorimetry.as_str() {
            "BT2020" => "bt2020",
            "BT601" => "bt601",
            _ => "bt709",
        };
        format!(
            "video/x-raw,format={},width={},height={},framerate={}/{},pixel-aspect-ratio=1/1,{interlace},colorimetry={colorimetry}",
            self.gst_format(),
            self.width,
            self.height,
            self.rate_num,
            self.rate_den,
        )
    }

    /// Duration of one frame, ns.
    pub fn frame_ns(&self) -> u64 {
        1_000_000_000u64 * self.rate_den as u64 / self.rate_num as u64
    }

    pub fn gst_format(&self) -> &'static str {
        match self.depth {
            8 => "UYVY",
            _ => "UYVP",
        }
    }

    /// RTP ticks (90 kHz) between the two fields of an interlaced frame.
    pub fn field_ticks(&self) -> u32 {
        (90_000u64 * self.rate_den as u64 / (2 * self.rate_num as u64)) as u32
    }

    pub fn describe(&self) -> String {
        let rate = if self.rate_den == 1 {
            format!("{}", self.rate_num)
        } else {
            format!("{:.2}", self.rate_num as f64 / self.rate_den as f64)
        };
        let scan = if self.interlaced { "i" } else { "p" };
        let fps = if self.interlaced {
            // Conventional naming: 1080i50 = 25 frames/s.
            if self.rate_den == 1 {
                format!("{}", self.rate_num * 2)
            } else {
                format!("{:.2}", 2.0 * self.rate_num as f64 / self.rate_den as f64)
            }
        } else {
            rate
        };
        format!("{}{scan}{fps} {}-bit 4:2:2", self.height, self.depth)
    }
}

/// Video format of the first `m=video` section in `sdp`. Both 2022-7 legs
/// carry the same essence, so the first one is enough.
pub fn parse_sdp(sdp: &str) -> Result<VideoFormat, String> {
    let mut in_video = false;
    let mut fmtp: Option<&str> = None;
    for raw in sdp.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if let Some(m) = line.strip_prefix("m=") {
            if in_video && fmtp.is_some() {
                break;
            }
            in_video = m.starts_with("video ");
            continue;
        }
        if in_video && fmtp.is_none() {
            if let Some(rest) = line.strip_prefix("a=fmtp:") {
                fmtp = Some(rest.split_once(' ').map(|(_, p)| p).unwrap_or(""));
            }
        }
    }
    let fmtp = fmtp.ok_or("SDP has no video a=fmtp line")?;
    parse_fmtp(fmtp)
}

pub fn parse_fmtp(fmtp: &str) -> Result<VideoFormat, String> {
    let mut width = None;
    let mut height = None;
    let mut rate = None;
    let mut sampling = None;
    let mut depth = None;
    let mut interlaced = false;
    let mut segmented = false;
    let mut colorimetry = String::from("BT709");
    let mut tcs = String::from("SDR");
    for part in fmtp.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (k, v) = part.split_once('=').map(|(k, v)| (k.trim(), v.trim())).unwrap_or((part, ""));
        match k {
            "width" => width = v.parse::<u32>().ok(),
            "height" => height = v.parse::<u32>().ok(),
            "exactframerate" => rate = parse_rate(v),
            "sampling" => sampling = Some(v.to_string()),
            "depth" => depth = v.parse::<u8>().ok(),
            "interlace" => interlaced = v.is_empty() || v == "1",
            "segmented" => segmented = v.is_empty() || v == "1",
            "colorimetry" => colorimetry = v.to_string(),
            "TCS" => tcs = v.to_string(),
            _ => {}
        }
    }
    let width = width.ok_or("fmtp: no width")?;
    let height = height.ok_or("fmtp: no height")?;
    let (rate_num, rate_den) = rate.ok_or("fmtp: no/invalid exactframerate")?;
    let sampling = sampling.ok_or("fmtp: no sampling")?;
    let depth = depth.ok_or("fmtp: no depth")?;
    if sampling != "YCbCr-4:2:2" {
        return Err(format!("unsupported sampling {sampling} (only YCbCr-4:2:2)"));
    }
    if depth != 8 && depth != 10 {
        return Err(format!("unsupported depth {depth} (only 8/10)"));
    }
    if segmented {
        return Err("segmented (PsF) video is not supported".into());
    }
    if width == 0 || height == 0 || width % 2 != 0 || width > 8192 || height > 8192 {
        return Err(format!("unsupported size {width}x{height}"));
    }
    if interlaced && height % 2 != 0 {
        return Err("interlaced height must be even".into());
    }
    Ok(VideoFormat { width, height, rate_num, rate_den, interlaced, depth, colorimetry, tcs })
}

fn parse_rate(v: &str) -> Option<(u32, u32)> {
    let (n, d) = match v.split_once('/') {
        Some((n, d)) => (n.trim().parse().ok()?, d.trim().parse().ok()?),
        None => (v.parse().ok()?, 1),
    };
    (n > 0 && d > 0).then_some((n, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\no=- 1 1 IN IP4 192.0.2.1\r\ns=x\r\nt=0 0\r\n\
        m=audio 5004 RTP/AVP 97\r\na=fmtp:97 channel-order=SMPTE2110.(ST)\r\n\
        m=video 20000 RTP/AVP 96\r\na=rtpmap:96 raw/90000\r\n\
        a=fmtp:96 width=1920; height=1080; exactframerate=50; sampling=YCbCr-4:2:2; depth=10; \
        colorimetry=BT709; TCS=SDR; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n";

    #[test]
    fn parses_1080p50_10bit() {
        let f = parse_sdp(SDP).unwrap();
        assert_eq!((f.width, f.height, f.rate_num, f.rate_den, f.depth), (1920, 1080, 50, 1, 10));
        assert!(!f.interlaced);
        assert_eq!(f.line_bytes(), 4800);
        assert_eq!(f.stride(), 4800);
        assert_eq!(f.gst_format(), "UYVP");
        assert_eq!(f.describe(), "1080p50 10-bit 4:2:2");
        assert_eq!(f.frame_ns(), 20_000_000);
        assert!(f.caps().contains("format=UYVP,width=1920,height=1080,framerate=50/1"));
    }

    #[test]
    fn parses_interlace_and_fractional_rate() {
        let f = parse_fmtp("width=1920; height=1080; exactframerate=30000/1001; sampling=YCbCr-4:2:2; depth=8; interlace").unwrap();
        assert!(f.interlaced);
        assert_eq!((f.rate_num, f.rate_den), (30000, 1001));
        assert_eq!(f.field_ticks(), 1501);
        assert_eq!(f.gst_format(), "UYVY");
        assert_eq!(f.line_bytes(), 3840);
        let f = parse_fmtp("width=1920; height=1080; exactframerate=25; sampling=YCbCr-4:2:2; depth=10; interlace").unwrap();
        assert_eq!(f.field_ticks(), 1800);
        assert_eq!(f.describe(), "1080i50 10-bit 4:2:2");
    }

    #[test]
    fn rejects_unsupported() {
        assert!(parse_fmtp("width=1920; height=1080; exactframerate=50; sampling=RGB; depth=10").is_err());
        assert!(parse_fmtp("width=1920; height=1080; exactframerate=50; sampling=YCbCr-4:2:2; depth=12").is_err());
        assert!(parse_fmtp("width=1920; height=1080; sampling=YCbCr-4:2:2; depth=10").is_err());
    }

    #[test]
    fn stride_is_4_byte_aligned() {
        // 1278 px * 5/2 = 3195 bytes -> stride 3196
        let f = parse_fmtp("width=1278; height=720; exactframerate=50; sampling=YCbCr-4:2:2; depth=10").unwrap();
        assert_eq!(f.line_bytes(), 3195);
        assert_eq!(f.stride(), 3196);
    }
}
