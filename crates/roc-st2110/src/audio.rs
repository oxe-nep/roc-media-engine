//! ST 2110-30 (AES67-style PCM) receive: SDP format and the ST 2022-7
//! merge/jitter buffer.
//!
//! Samples are placed in a ring indexed by RTP timestamp (the media clock), so
//! merging the two legs needs no sequence bookkeeping: a sample written once
//! is simply skipped when the other leg delivers it again, and a sample no leg
//! delivered stays silent. Output is fixed-size chunks of 8 channels S32LE
//! 48 kHz (the first 8 source channels, padded with silence if fewer), the
//! layout the channel capture graph expects; `push_full` also hands over the
//! first 16 channels (for the audio monitor).

use serde::Serialize;

use crate::assembler::{LegStats, LEGS};
use crate::rtp::parse_rtp;

/// Channels delivered to the capture graph.
pub const OUT_CHANNELS: usize = 8;
/// Channels kept in the ring and offered to the audio monitor.
pub const MON_CHANNELS: usize = 16;
/// Frames per output chunk (5 ms at 48 kHz).
pub const CHUNK: u32 = 240;
/// How far behind the newest sample a chunk is held for the other leg
/// (10 ms). The legs' paths can differ by several ms (3 ms was too short:
/// the later leg's packets arrived after their chunk was played out); the
/// channel graph allows 100 ms.
pub const DELAY: u32 = 480;
/// Ring size in frames (power of two; ~1.4 s at 48 kHz).
const RING: u32 = 1 << 16;
const MASK: u32 = RING - 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AudioFormat {
    /// Bytes per sample: 3 (L24) or 2 (L16).
    pub bytes: u8,
    pub rate: u32,
    pub channels: u32,
    /// Packet time in microseconds, when the SDP gives one.
    pub ptime_us: Option<u32>,
}

impl AudioFormat {
    pub fn describe(&self) -> String {
        let pt = match self.ptime_us {
            Some(us) if us < 1000 => format!(", {us} µs packets"),
            Some(us) => format!(", {} ms packets", us as f64 / 1000.0),
            None => String::new(),
        };
        format!("L{} {} kHz {} ch{pt}", self.bytes as u32 * 8, self.rate / 1000, self.channels)
    }
}

/// Audio format of the first `m=audio` section.
pub fn parse_sdp(sdp: &str) -> Result<AudioFormat, String> {
    let mut in_audio = false;
    let mut pt: Option<String> = None;
    let mut rtpmap: Option<String> = None;
    let mut ptime: Option<f64> = None;
    for raw in sdp.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if let Some(m) = line.strip_prefix("m=") {
            if in_audio && rtpmap.is_some() {
                break;
            }
            in_audio = m.starts_with("audio ");
            pt = in_audio.then(|| m.split_whitespace().nth(3).unwrap_or("").to_string());
            continue;
        }
        if !in_audio {
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            if let Some((p, enc)) = rest.split_once(' ') {
                if pt.as_deref().is_none_or(|x| x == p) && rtpmap.is_none() {
                    rtpmap = Some(enc.trim().to_string());
                }
            }
        } else if let Some(v) = line.strip_prefix("a=ptime:") {
            ptime = v.trim().parse::<f64>().ok();
        }
    }
    let rtpmap = rtpmap.ok_or("SDP has no audio a=rtpmap line")?;
    let mut parts = rtpmap.split('/');
    let enc = parts.next().unwrap_or("");
    let rate: u32 = parts.next().and_then(|r| r.parse().ok()).ok_or("rtpmap: no clock rate")?;
    let channels: u32 = parts.next().map(|c| c.parse().unwrap_or(0)).unwrap_or(1);
    let bytes = match enc.to_ascii_uppercase().as_str() {
        "L24" => 3,
        "L16" => 2,
        other => return Err(format!("unsupported audio encoding {other} (L24/L16 only)")),
    };
    if rate != 48_000 {
        return Err(format!("unsupported sample rate {rate} (48 kHz only)"));
    }
    if channels == 0 || channels > 64 {
        return Err(format!("unsupported channel count {channels}"));
    }
    let ptime_us = ptime.filter(|p| *p > 0.0).map(|p| (p * 1000.0).round() as u32);
    Ok(AudioFormat { bytes, rate, channels, ptime_us })
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AudioStats {
    pub chunks: u64,
    pub packets_used: u64,
    pub packets_dup: u64,
    pub packets_late: u64,
    pub packets_bad: u64,
    /// Sample frames no leg delivered (played as silence).
    pub frames_lost: u64,
    pub resets: u64,
    pub legs: [LegStats; LEGS],
}

pub struct AudioAssembler {
    fmt: AudioFormat,
    ring: Vec<i32>,
    written: Vec<bool>,
    /// Timestamp of the next frame to emit.
    read_ts: Option<u32>,
    /// One past the newest frame written.
    head: u32,
    leg_seq: [Option<u16>; LEGS],
    /// The last chunk, all kept channels (`CHUNK` × `MON_CHANNELS`, samples
    /// in the top 24 bits).
    full: Vec<i32>,
    pub stats: AudioStats,
}

impl AudioAssembler {
    pub fn new(fmt: AudioFormat) -> Self {
        AudioAssembler {
            fmt,
            ring: vec![0; (RING as usize) * MON_CHANNELS],
            written: vec![false; RING as usize],
            read_ts: None,
            head: 0,
            leg_seq: [None; LEGS],
            full: vec![0; CHUNK as usize * MON_CHANNELS],
            stats: AudioStats::default(),
        }
    }

    pub fn format(&self) -> &AudioFormat {
        &self.fmt
    }

    fn reset(&mut self) {
        self.ring.iter_mut().for_each(|s| *s = 0);
        self.written.iter_mut().for_each(|w| *w = false);
        self.read_ts = None;
        self.stats.resets += 1;
    }

    /// Feed one RTP packet from `leg`; complete chunks go to `emit` as (RTP
    /// timestamp of the first frame, interleaved S32LE bytes: `CHUNK` frames ×
    /// `OUT_CHANNELS`).
    pub fn push(&mut self, leg: usize, pkt: &[u8], emit: &mut impl FnMut(u32, Vec<u8>)) {
        self.push_full(leg, pkt, &mut |ts, c, _| emit(ts, c));
    }

    /// Source channels kept (at most `MON_CHANNELS`).
    pub fn kept_channels(&self) -> usize {
        (self.fmt.channels as usize).min(MON_CHANNELS)
    }

    /// As `push`; `emit` also gets the chunk's first `MON_CHANNELS` channels
    /// (interleaved i32, samples in the top 24 bits).
    pub fn push_full(&mut self, leg: usize, pkt: &[u8], emit: &mut impl FnMut(u32, Vec<u8>, &[i32])) {
        let leg = leg.min(LEGS - 1);
        let Some(rtp) = parse_rtp(pkt) else {
            self.stats.packets_bad += 1;
            return;
        };
        let frame_bytes = self.fmt.channels as usize * self.fmt.bytes as usize;
        if rtp.payload.is_empty() || rtp.payload.len() % frame_bytes != 0 {
            self.stats.packets_bad += 1;
            return;
        }
        let n = (rtp.payload.len() / frame_bytes) as u32;

        let ls = &mut self.stats.legs[leg];
        ls.packets += 1;
        ls.bytes += pkt.len() as u64;
        if ls.ssrc != Some(rtp.ssrc) {
            let changed = ls.ssrc.is_some();
            ls.ssrc = Some(rtp.ssrc);
            self.leg_seq[leg] = None;
            if changed {
                self.reset();
            }
        }
        if let Some(last) = self.leg_seq[leg] {
            let d = rtp.seq.wrapping_sub(last) as i16;
            if d > 1 {
                self.stats.legs[leg].lost += (d - 1) as u64;
            }
            if d > 0 {
                self.leg_seq[leg] = Some(rtp.seq);
            }
        } else {
            self.leg_seq[leg] = Some(rtp.seq);
        }

        let ts = rtp.timestamp;
        let read = match self.read_ts {
            Some(r) => r,
            None => {
                self.read_ts = Some(ts);
                self.head = ts;
                ts
            }
        };
        let off = ts.wrapping_sub(read) as i32;
        if off < 0 || off as u32 >= RING / 2 {
            if off < -(RING as i32 / 2) || off >= 0 {
                // Far outside the window: the source jumped (restart / re-route).
                self.reset();
                self.read_ts = Some(ts);
                self.head = ts;
            } else {
                // Its chunk already went out.
                self.stats.packets_late += 1;
                let ls = &mut self.stats.legs[leg];
                ls.late += 1;
                let behind_us = self.head.wrapping_sub(ts) as u64 * 1_000_000 / self.fmt.rate as u64;
                ls.late_max_us = ls.late_max_us.max(behind_us);
                return;
            }
        }

        let first = (ts & MASK) as usize;
        let last = (ts.wrapping_add(n - 1) & MASK) as usize;
        if self.written[first] && self.written[last] {
            self.stats.packets_dup += 1;
            return;
        }
        self.stats.packets_used += 1;
        self.stats.legs[leg].used += 1;

        let ch_in = self.fmt.channels as usize;
        let ch = ch_in.min(MON_CHANNELS);
        let bps = self.fmt.bytes as usize;
        let p = rtp.payload;
        for i in 0..n as usize {
            let idx = (ts.wrapping_add(i as u32) & MASK) as usize;
            if self.written[idx] {
                continue;
            }
            self.written[idx] = true;
            let src = &p[i * frame_bytes..];
            let dst = &mut self.ring[idx * MON_CHANNELS..idx * MON_CHANNELS + ch];
            for (c, d) in dst.iter_mut().enumerate() {
                let s = &src[c * bps..c * bps + bps];
                *d = if bps == 3 {
                    i32::from_be_bytes([s[0], s[1], s[2], 0])
                } else {
                    i32::from_be_bytes([s[0], s[1], 0, 0])
                };
            }
        }
        let end = ts.wrapping_add(n);
        if end.wrapping_sub(self.head) as i32 > 0 {
            self.head = end;
        }

        while let Some(r) = self.read_ts {
            if (self.head.wrapping_sub(r) as i32) < (CHUNK + DELAY) as i32 {
                break;
            }
            let chunk = self.take_chunk(r);
            emit(r, chunk, &self.full);
            self.read_ts = Some(r.wrapping_add(CHUNK));
        }
    }

    fn take_chunk(&mut self, from: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(CHUNK as usize * OUT_CHANNELS * 4);
        for f in 0..CHUNK as usize {
            let idx = (from.wrapping_add(f as u32) & MASK) as usize;
            if !self.written[idx] {
                self.stats.frames_lost += 1;
            }
            self.written[idx] = false;
            let src = &mut self.ring[idx * MON_CHANNELS..(idx + 1) * MON_CHANNELS];
            for s in &src[..OUT_CHANNELS] {
                out.extend_from_slice(&s.to_le_bytes());
            }
            self.full[f * MON_CHANNELS..(f + 1) * MON_CHANNELS].copy_from_slice(src);
            src.iter_mut().for_each(|s| *s = 0);
        }
        self.stats.chunks += 1;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\nm=video 20000 RTP/AVP 96\r\na=rtpmap:96 raw/90000\r\n\
        m=audio 30000 RTP/AVP 97\r\nc=IN IP4 239.1.1.1/64\r\na=ptime:0.125\r\na=rtpmap:97 L24/48000/16\r\n\
        m=audio 50030 RTP/AVP 97\r\na=rtpmap:97 L24/48000/16\r\n";

    #[test]
    fn parses_l24_16ch() {
        let f = parse_sdp(SDP).unwrap();
        assert_eq!(f, AudioFormat { bytes: 3, rate: 48000, channels: 16, ptime_us: Some(125) });
        assert_eq!(f.describe(), "L24 48 kHz 16 ch, 125 µs packets");
        let f = parse_sdp("m=audio 5004 RTP/AVP 98\na=rtpmap:98 L16/48000/2\na=ptime:1\n").unwrap();
        assert_eq!((f.bytes, f.channels, f.ptime_us), (2, 2, Some(1000)));
        assert!(parse_sdp("m=audio 5004 RTP/AVP 98\na=rtpmap:98 L24/96000/2\n").is_err());
        assert!(parse_sdp("m=audio 5004 RTP/AVP 98\na=rtpmap:98 AM824/48000/2\n").is_err());
    }

    /// L24 packet: `n` frames × `ch` channels; sample = (frame index of ts + i) * 256 + channel.
    fn pkt(seq: u16, ts: u32, n: u32, ch: u32, ssrc: u32) -> Vec<u8> {
        let mut v = vec![0x80, 97];
        v.extend_from_slice(&seq.to_be_bytes());
        v.extend_from_slice(&ts.to_be_bytes());
        v.extend_from_slice(&ssrc.to_be_bytes());
        for i in 0..n {
            for c in 0..ch {
                let s = (ts.wrapping_add(i) & 0xffff) * 256 + c;
                v.extend_from_slice(&s.to_be_bytes()[1..]);
            }
        }
        v
    }

    fn fmt(ch: u32) -> AudioFormat {
        AudioFormat { bytes: 3, rate: 48000, channels: ch, ptime_us: Some(125) }
    }

    /// Decode chunk sample (frame f, channel c) back to i32 >> 8.
    fn sample(chunk: &[u8], f: usize, c: usize) -> i32 {
        let o = (f * OUT_CHANNELS + c) * 4;
        i32::from_le_bytes(chunk[o..o + 4].try_into().unwrap()) >> 8
    }

    #[test]
    fn full_chunk_keeps_16_channels() {
        let mut a = AudioAssembler::new(fmt(16));
        let mut full = Vec::new();
        for k in 0..160u32 {
            a.push_full(0, &pkt(k as u16, 1000 + k * 6, 6, 16, 1), &mut |_, _, f| full.push(f.to_vec()));
        }
        assert_eq!(a.kept_channels(), 16);
        assert_eq!(full.len(), 2);
        assert_eq!(full[0].len(), CHUNK as usize * MON_CHANNELS);
        assert_eq!(full[0][3 * MON_CHANNELS + 15] >> 8, 1003 * 256 + 15);
        assert_eq!(full[1][0] >> 8, 1240 * 256);
    }

    #[test]
    fn single_leg_chunks_in_order_with_first_8_channels() {
        let mut a = AudioAssembler::new(fmt(16));
        let mut out = Vec::new();
        let mut seq = 0u16;
        // 125 µs packets: 6 frames each. Feed 160 packets = 960 frames.
        for k in 0..160u32 {
            a.push(0, &pkt(seq, 1000 + k * 6, 6, 16, 1), &mut |_, c| out.push(c));
            seq = seq.wrapping_add(1);
        }
        // head = 1960; chunks while head - read >= 720: 1000, 1240 → 2 chunks
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].len(), CHUNK as usize * OUT_CHANNELS * 4);
        assert_eq!(sample(&out[0], 0, 0), 1000 * 256);
        assert_eq!(sample(&out[0], 5, 7), (1005 * 256 + 7));
        assert_eq!(sample(&out[1], 0, 3), (1240 * 256 + 3));
        assert_eq!(a.stats.frames_lost, 0);
        assert_eq!(a.stats.packets_dup, 0);
    }

    #[test]
    fn two_legs_fill_each_others_gaps() {
        let mut a = AudioAssembler::new(fmt(2));
        let mut out = Vec::new();
        for k in 0..160u32 {
            let p = pkt(k as u16, k * 6, 6, 2, 9);
            // Red and blue each lose every 10th packet, never the same one.
            if k % 10 != 3 {
                a.push(0, &p, &mut |_, c| out.push(c));
            }
            if k % 10 != 7 {
                a.push(1, &p, &mut |_, c| out.push(c));
            }
        }
        assert_eq!(a.stats.frames_lost, 0);
        assert!(a.stats.packets_dup > 90);
        assert_eq!(a.stats.legs[0].lost, 16);
        assert!(out.len() >= 2);
        for (i, ch) in out.iter().enumerate() {
            for f in 0..CHUNK as usize {
                let t = (i * CHUNK as usize + f) as i32;
                assert_eq!(sample(ch, f, 1), t * 256 + 1);
                assert_eq!(sample(ch, f, 2), 0, "channels beyond the source are silent");
            }
        }
    }

    #[test]
    fn loss_on_both_legs_is_silence() {
        let mut a = AudioAssembler::new(fmt(2));
        let mut out = Vec::new();
        for k in 0..160u32 {
            if k == 4 {
                continue;
            }
            a.push(0, &pkt(k as u16, k * 6, 6, 2, 9), &mut |_, c| out.push(c));
        }
        assert_eq!(a.stats.frames_lost, 6);
        assert_eq!(sample(&out[0], 24, 0), 0);
        assert_eq!(sample(&out[0], 30, 0), 30 * 256);
    }

    #[test]
    fn late_packet_after_emit_is_dropped_and_jump_resyncs() {
        let mut a = AudioAssembler::new(fmt(2));
        let mut out = 0;
        for k in 0..120u32 {
            a.push(0, &pkt(k as u16, k * 6, 6, 2, 9), &mut |_, _| out += 1);
        }
        assert_eq!(out, 1);
        a.push(1, &pkt(0, 0, 6, 2, 9), &mut |_, _| out += 1);
        assert_eq!(a.stats.packets_late, 1);
        assert_eq!(a.stats.legs[1].late, 1);
        assert_eq!(a.stats.legs[1].late_max_us, 15_000, "720 frames behind the newest sample");
        // Source jumps far ahead (new timeline): resync instead of emitting a second of silence.
        a.push(0, &pkt(120, 10_000_000, 6, 2, 9), &mut |_, _| out += 1);
        assert_eq!(a.stats.resets, 1);
        assert_eq!(out, 1);
    }

    #[test]
    fn timestamp_wrap() {
        let mut a = AudioAssembler::new(fmt(2));
        let mut out = Vec::new();
        let base = u32::MAX - 300;
        for k in 0..120u32 {
            a.push(0, &pkt(k as u16, base.wrapping_add(k * 6), 6, 2, 9), &mut |_, c| out.push(c));
        }
        assert_eq!(out.len(), 1);
        assert_eq!(a.stats.frames_lost, 0);
    }
}
