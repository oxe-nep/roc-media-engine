//! ST 2022-7 merge and ST 2110-20 frame assembly.
//!
//! Packets from both legs go through one sequence-number window: the first
//! copy of each packet is used, the other is a duplicate. Payload is copied
//! straight into the frame buffer (2110-20 pgroups for 4:2:2 8/10-bit are
//! UYVY/UYVP byte for byte). A frame is emitted as soon as all its payload
//! bytes have arrived; with loss on both legs it is emitted incomplete when a
//! third frame starts (at most one frame of extra latency, only on loss).

use std::collections::VecDeque;

use serde::Serialize;

use crate::format::VideoFormat;
use crate::pool::{FrameBuf, FramePool};
use crate::rtp::{parse_2110_20, parse_rtp};

pub const LEGS: usize = 2;

/// Frames in assembly at once (current + one lagging behind on loss).
const MAX_SLOTS: usize = 2;

pub struct Frame {
    pub buf: crate::pool::FrameData,
    /// RTP timestamp of the frame (first field for interlaced).
    pub rtp_ts: u32,
    pub complete: bool,
    pub missing_bytes: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LegStats {
    pub packets: u64,
    pub bytes: u64,
    /// Packets this leg delivered first (the ones used).
    pub used: u64,
    /// Sequence numbers this leg skipped (lost on this leg alone).
    pub lost: u64,
    pub ssrc: Option<u32>,
    /// Audio: packets that arrived after their samples were played out.
    #[serde(skip_serializing_if = "is_zero")]
    pub late: u64,
    /// Audio: how far the latest late packet trailed the newest sample
    /// (worst of the last ~10 s), µs.
    #[serde(skip_serializing_if = "is_zero")]
    pub late_max_us: u64,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AsmStats {
    pub frames: u64,
    /// Frames emitted with payload missing (lost on both legs).
    pub frames_incomplete: u64,
    /// Whole frames never seen (gaps in the frame timestamps).
    pub frames_missing: u64,
    /// First frame after a (re)start that began before we joined; dropped.
    pub frames_joined_partial: u64,
    pub missing_bytes: u64,
    /// Packets the sender sent (merged sequence range) since start.
    pub packets_expected: u64,
    pub packets_used: u64,
    pub packets_dup: u64,
    pub packets_late: u64,
    pub packets_bad: u64,
    pub resets: u64,
    pub legs: [LegStats; LEGS],
}

struct Slot {
    key: u32,
    buf: FrameBuf,
    filled: usize,
}

pub struct Assembler {
    fmt: VideoFormat,
    stride: usize,
    line_bytes: usize,
    payload_bytes: usize,
    pg_bytes: usize,
    pg_pixels: usize,
    field_ticks: u32,
    pool: FramePool,
    slots: VecDeque<Slot>,
    last_emitted: Option<u32>,
    win: SeqWindow,
    leg_seq: [Option<u32>; LEGS],
    /// First and newest merged sequence number of the current epoch, and the
    /// expected-packet count of earlier epochs (before resets).
    seq_first: Option<u32>,
    seq_head: u32,
    expected_before: u64,
    /// Gaps before the first frame of an epoch (we joined mid-frame): not loss.
    join_gaps: u64,
    /// expected - used when the current epoch began.
    epoch_raw_base: u64,
    /// Nominal RTP ticks between frames.
    frame_ticks: f64,
    pub stats: AsmStats,
}

impl Assembler {
    pub fn new(fmt: VideoFormat) -> Self {
        let (pg_bytes, pg_pixels) = fmt.pgroup();
        let (fmt_rate_num, fmt_rate_den) = (fmt.rate_num.max(1), fmt.rate_den.max(1));
        Assembler {
            stride: fmt.stride(),
            line_bytes: fmt.line_bytes(),
            payload_bytes: fmt.payload_bytes(),
            field_ticks: if fmt.interlaced { fmt.field_ticks() } else { 0 },
            pool: FramePool::new(fmt.frame_bytes()),
            pg_bytes,
            pg_pixels,
            fmt,
            slots: VecDeque::new(),
            last_emitted: None,
            win: SeqWindow::new(),
            leg_seq: [None; LEGS],
            seq_first: None,
            seq_head: 0,
            expected_before: 0,
            join_gaps: 0,
            epoch_raw_base: 0,
            frame_ticks: 90_000.0 * fmt_rate_den as f64 / fmt_rate_num as f64,
            stats: AsmStats::default(),
        }
    }

    pub fn format(&self) -> &VideoFormat {
        &self.fmt
    }

    /// Pre-allocate frame buffers (call before the stream starts).
    pub fn prefill(&self, n: usize) {
        self.pool.prefill(n);
    }

    /// Feed one RTP packet (UDP payload) received on `leg`.
    pub fn push(&mut self, leg: usize, pkt: &[u8], emit: &mut impl FnMut(Frame)) {
        let leg = leg.min(LEGS - 1);
        let Some(rtp) = parse_rtp(pkt) else {
            self.stats.packets_bad += 1;
            return;
        };
        let Some(p) = parse_2110_20(&rtp) else {
            self.stats.packets_bad += 1;
            return;
        };

        let ls = &mut self.stats.legs[leg];
        ls.packets += 1;
        ls.bytes += pkt.len() as u64;
        if ls.ssrc != Some(rtp.ssrc) {
            if ls.ssrc.is_some() {
                // Source changed (re-route or sender restart): start over.
                self.reset(emit);
            }
            self.stats.legs[leg].ssrc = Some(rtp.ssrc);
            self.leg_seq[leg] = None;
        }
        if let Some(last) = self.leg_seq[leg] {
            let d = p.seq32.wrapping_sub(last) as i32;
            if d > 1 && d < 1 << 20 {
                self.stats.legs[leg].lost += (d - 1) as u64;
            }
            if d > 0 {
                self.leg_seq[leg] = Some(p.seq32);
            }
        } else {
            self.leg_seq[leg] = Some(p.seq32);
        }

        match self.win.check(p.seq32) {
            Seen::New => {}
            Seen::Dup => {
                self.stats.packets_dup += 1;
                return;
            }
            Seen::Stale => {
                self.stats.packets_late += 1;
                return;
            }
            Seen::Restarted => {
                self.stats.resets += 1;
                self.new_epoch();
            }
        }
        match self.seq_first {
            None => {
                self.seq_first = Some(p.seq32);
                self.seq_head = p.seq32;
            }
            Some(_) if (p.seq32.wrapping_sub(self.seq_head) as i32) > 0 => self.seq_head = p.seq32,
            Some(_) => {}
        }
        self.stats.legs[leg].used += 1;
        self.stats.packets_used += 1;

        let field = p.srds[0].field;
        let key = if field && self.field_ticks > 0 {
            rtp.timestamp.wrapping_sub(self.field_ticks)
        } else {
            rtp.timestamp
        };
        let Some(idx) = self.slot_for(key, emit) else {
            self.stats.packets_late += 1;
            return;
        };

        let interlaced = self.fmt.interlaced;
        let height = self.fmt.height as usize;
        let slot = &mut self.slots[idx];
        let buf = slot.buf.as_mut();
        let mut data = p.data;
        let mut bad = false;
        for srd in &p.srds[..p.n_srd] {
            let len = srd.length as usize;
            if data.len() < len {
                bad = true;
                break;
            }
            let (chunk, rest) = data.split_at(len);
            data = rest;
            let line = if interlaced { srd.row as usize * 2 + srd.field as usize } else { srd.row as usize };
            let off = srd.offset as usize / self.pg_pixels * self.pg_bytes;
            if line >= height || off + len > self.line_bytes {
                bad = true;
                continue;
            }
            let dst = line * self.stride + off;
            buf[dst..dst + len].copy_from_slice(chunk);
            slot.filled += len;
        }
        if bad {
            self.stats.packets_bad += 1;
        }
        if slot.filled >= self.payload_bytes {
            // Older, still incomplete frames go out first to keep order.
            for _ in 0..idx {
                self.emit_front(emit);
            }
            self.emit_front(emit);
        }
    }

    /// Slot index for frame `key`, creating it (and pushing out the oldest)
    /// if needed. `None` if the packet belongs to a frame already emitted.
    fn slot_for(&mut self, key: u32, emit: &mut impl FnMut(Frame)) -> Option<usize> {
        let tol: i32 = if self.field_ticks > 0 { 2 } else { 0 };
        if let Some(i) = self.slots.iter().position(|s| (key.wrapping_sub(s.key) as i32).abs() <= tol) {
            return Some(i);
        }
        if let Some(last) = self.last_emitted {
            if key.wrapping_sub(last) as i32 <= tol {
                return None;
            }
        }
        while self.slots.len() >= MAX_SLOTS {
            self.emit_front(emit);
        }
        let pos = self
            .slots
            .iter()
            .position(|s| (key.wrapping_sub(s.key) as i32) < 0)
            .unwrap_or(self.slots.len());
        self.slots.insert(pos, Slot { key, buf: self.pool.get(), filled: 0 });
        Some(pos)
    }

    /// Merged packets never received on either leg (not recovered by
    /// 2022-7). Packets of the newest frame still in flight count until they
    /// arrive, so this can be a few packets high for a moment.
    pub fn packets_unrecovered(&self) -> u64 {
        self.raw_gaps().saturating_sub(self.join_gaps)
    }

    fn raw_gaps(&self) -> u64 {
        self.packets_expected().saturating_sub(self.stats.packets_used)
    }

    pub fn packets_expected(&self) -> u64 {
        let cur = self.seq_first.map_or(0, |f| self.seq_head.wrapping_sub(f) as u64 + 1);
        self.expected_before + cur
    }

    /// Sequence numbering restarted: close the current expected range.
    fn new_epoch(&mut self) {
        self.expected_before = self.packets_expected();
        self.seq_first = None;
        self.epoch_raw_base = self.raw_gaps();
    }

    fn emit_front(&mut self, emit: &mut impl FnMut(Frame)) {
        let Some(s) = self.slots.pop_front() else { return };
        if self.last_emitted.is_none() && s.filled < self.payload_bytes {
            // First frame after start / source change: we joined mid-frame.
            // Not a loss, and not worth showing (the rest is stale pool data).
            self.stats.frames_joined_partial += 1;
            self.join_gaps += self.raw_gaps().saturating_sub(self.epoch_raw_base);
            self.last_emitted = Some(s.key);
            return;
        }
        if let Some(last) = self.last_emitted {
            let d = s.key.wrapping_sub(last) as i32;
            if d > 0 && (d as f64) < self.frame_ticks * 500.0 {
                let gap = (d as f64 / self.frame_ticks).round() as u64;
                self.stats.frames_missing += gap.saturating_sub(1);
            }
        }
        let complete = s.filled >= self.payload_bytes;
        let missing = self.payload_bytes.saturating_sub(s.filled);
        self.stats.frames += 1;
        if !complete {
            self.stats.frames_incomplete += 1;
            self.stats.missing_bytes += missing as u64;
        }
        self.last_emitted = Some(s.key);
        emit(Frame { buf: crate::pool::FrameData::Owned(s.buf), rtp_ts: s.key, complete, missing_bytes: missing });
    }

    /// Drop everything in flight (source change).
    fn reset(&mut self, emit: &mut impl FnMut(Frame)) {
        while !self.slots.is_empty() {
            self.emit_front(emit);
        }
        self.last_emitted = None;
        self.win = SeqWindow::new();
        self.leg_seq = [None; LEGS];
        self.new_epoch();
        self.stats.resets += 1;
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    New,
    Dup,
    /// Too far behind the newest sequence number to track.
    Stale,
    /// A long run of stale packets: the sender restarted its sequence; the
    /// window was reset and this packet is new.
    Restarted,
}

/// Sliding bitmap of recently seen 32-bit sequence numbers.
struct SeqWindow {
    bits: Vec<u64>,
    head: Option<u32>,
    stale_run: u32,
}

const WIN: u32 = 1 << 16;

impl SeqWindow {
    fn new() -> Self {
        SeqWindow { bits: vec![0; (WIN / 64) as usize], head: None, stale_run: 0 }
    }

    fn bit(s: u32) -> (usize, u64) {
        let i = s % WIN;
        ((i / 64) as usize, 1u64 << (i % 64))
    }

    fn set(&mut self, s: u32) {
        let (w, m) = Self::bit(s);
        self.bits[w] |= m;
    }

    fn check(&mut self, s: u32) -> Seen {
        let Some(h) = self.head else {
            self.head = Some(s);
            self.set(s);
            return Seen::New;
        };
        let d = s.wrapping_sub(h) as i32;
        if d > 0 {
            if d as u32 >= WIN {
                self.bits.iter_mut().for_each(|w| *w = 0);
            } else {
                for x in 1..=d as u32 {
                    let (w, m) = Self::bit(h.wrapping_add(x));
                    self.bits[w] &= !m;
                }
            }
            self.head = Some(s);
            self.stale_run = 0;
            self.set(s);
            return Seen::New;
        }
        if d.unsigned_abs() >= WIN {
            self.stale_run += 1;
            if self.stale_run > 256 {
                *self = SeqWindow::new();
                self.check(s);
                return Seen::Restarted;
            }
            return Seen::Stale;
        }
        let (w, m) = Self::bit(s);
        if self.bits[w] & m != 0 {
            Seen::Dup
        } else {
            self.bits[w] |= m;
            Seen::New
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::parse_fmtp;
    use crate::rtp::tests::packet;
    use crate::rtp::Srd;

    /// Tiny 8x4 10-bit progressive format: 20 payload bytes per line.
    fn fmt(interlaced: bool) -> VideoFormat {
        let mut f = parse_fmtp("width=8; height=4; exactframerate=50; sampling=YCbCr-4:2:2; depth=10").unwrap();
        f.interlaced = interlaced;
        f.rate_num = 25;
        f
    }

    /// One packet per line; line `l` of frame `ts` filled with byte `ts as u8 + l`.
    fn frame_packets(seq0: u32, ts: u32, lines: usize) -> Vec<Vec<u8>> {
        (0..lines)
            .map(|l| {
                let d = vec![(ts as u8).wrapping_add(l as u8); 20];
                let srd = Srd { length: 20, field: false, row: l as u16, offset: 0 };
                packet(seq0 + l as u32, ts, l + 1 == lines, 7, &[(srd, &d)])
            })
            .collect()
    }

    fn collect(asm: &mut Assembler, feed: &[(usize, Vec<u8>)]) -> Vec<(u32, bool, Vec<u8>)> {
        let mut out = Vec::new();
        for (leg, p) in feed {
            asm.push(*leg, p, &mut |f: Frame| out.push((f.rtp_ts, f.complete, f.buf.as_ref().to_vec())));
        }
        out
    }

    #[test]
    fn single_leg_frames_are_assembled() {
        let mut asm = Assembler::new(fmt(false));
        let mut feed = Vec::new();
        for (i, ts) in [1000u32, 2800].iter().enumerate() {
            feed.extend(frame_packets(i as u32 * 4, *ts, 4).into_iter().map(|p| (0, p)));
        }
        let out = collect(&mut asm, &feed);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|f| f.1));
        assert_eq!(out[0].0, 1000);
        assert_eq!(&out[0].2[20..40], &[(1000u32 as u8).wrapping_add(1); 20]);
        assert_eq!(asm.stats.frames, 2);
        assert_eq!(asm.stats.packets_dup, 0);
    }

    #[test]
    fn dual_leg_merge_fills_losses_from_either_side() {
        let mut asm = Assembler::new(fmt(false));
        let pk = frame_packets(100, 5000, 4);
        // Red loses line 1, blue loses line 2; together the frame is whole.
        let feed = vec![(0, pk[0].clone()), (1, pk[0].clone()), (0, pk[2].clone()), (1, pk[1].clone()), (0, pk[3].clone()), (1, pk[3].clone())];
        let out = collect(&mut asm, &feed);
        assert_eq!(out.len(), 1);
        assert!(out[0].1, "merged frame is complete");
        assert_eq!(asm.stats.packets_dup, 2);
        assert_eq!(asm.stats.legs[0].lost, 1);
        assert_eq!(asm.stats.legs[1].lost, 1);
        assert_eq!(asm.stats.frames_incomplete, 0);
    }

    #[test]
    fn loss_on_both_legs_emits_incomplete_frame_in_order() {
        let mut asm = Assembler::new(fmt(false));
        let mut feed: Vec<(usize, Vec<u8>)> = frame_packets(0, 1000, 4).into_iter().map(|p| (0, p)).collect();
        let a = frame_packets(4, 4600, 4);
        feed.extend(a.iter().enumerate().filter(|(i, _)| *i != 2).map(|(_, p)| (0, p.clone())));
        feed.extend(frame_packets(8, 8200, 4).into_iter().map(|p| (0, p)));
        feed.extend(frame_packets(12, 11800, 4).into_iter().map(|p| (0, p)));
        let out = collect(&mut asm, &feed);
        let ts: Vec<_> = out.iter().map(|f| (f.0, f.1)).collect();
        assert_eq!(ts, vec![(1000, true), (4600, false), (8200, true), (11800, true)]);
        assert_eq!(asm.stats.frames_incomplete, 1);
        assert_eq!(asm.stats.missing_bytes, 20);
    }

    #[test]
    fn counts_missing_frames_and_unrecovered_packets() {
        // fmt(): 25 fps -> 3600 ticks/frame.
        let mut asm = Assembler::new(fmt(false));
        let mut feed: Vec<(usize, Vec<u8>)> = Vec::new();
        feed.extend(frame_packets(0, 1000, 4).into_iter().map(|p| (0, p)));
        // Frame 4600 (seq 4..8) never arrives on either leg.
        let c = frame_packets(8, 8200, 4);
        // Line 1 of frame 8200 is lost on red, recovered from blue.
        feed.extend([(0, c[0].clone()), (1, c[1].clone()), (0, c[2].clone()), (0, c[3].clone())]);
        feed.extend(frame_packets(12, 11800, 4).into_iter().map(|p| (0, p)));
        let out = collect(&mut asm, &feed);
        assert_eq!(out.len(), 3);
        assert_eq!(asm.stats.frames_missing, 1);
        assert_eq!(asm.packets_expected(), 16);
        assert_eq!(asm.packets_unrecovered(), 4, "the missing frame's packets");
        assert_eq!(asm.stats.frames_incomplete, 0);
    }

    #[test]
    fn joined_mid_frame_first_frame_is_dropped() {
        let mut asm = Assembler::new(fmt(false));
        let a = frame_packets(0, 1000, 4);
        let mut feed: Vec<(usize, Vec<u8>)> = a[2..].iter().map(|p| (0, p.clone())).collect();
        feed.extend(frame_packets(4, 4600, 4).into_iter().map(|p| (0, p)));
        feed.extend(frame_packets(8, 8200, 4).into_iter().map(|p| (0, p)));
        let out = collect(&mut asm, &feed);
        assert_eq!(out.iter().map(|f| f.0).collect::<Vec<_>>(), vec![4600, 8200]);
        assert_eq!(asm.stats.frames_joined_partial, 1);
        assert_eq!(asm.stats.frames_incomplete, 0);
        assert_eq!(asm.stats.frames_missing, 0);
        assert_eq!(asm.packets_unrecovered(), 0);
    }

    #[test]
    fn gaps_in_the_joined_frame_are_not_loss() {
        let mut asm = Assembler::new(fmt(false));
        let a = frame_packets(0, 1000, 4);
        // Joined frame: packets 1 and 3 seen, 2 missing.
        let mut feed: Vec<(usize, Vec<u8>)> = vec![(0, a[1].clone()), (0, a[3].clone())];
        feed.extend(frame_packets(4, 4600, 4).into_iter().map(|p| (0, p)));
        feed.extend(frame_packets(8, 8200, 4).into_iter().map(|p| (0, p)));
        collect(&mut asm, &feed);
        assert_eq!(asm.stats.frames_joined_partial, 1);
        assert_eq!(asm.packets_unrecovered(), 0);
    }

    #[test]
    fn lagging_leg_after_emit_is_counted_as_dup() {
        let mut asm = Assembler::new(fmt(false));
        let pk = frame_packets(0, 1000, 4);
        let mut feed: Vec<_> = pk.iter().map(|p| (0, p.clone())).collect();
        feed.extend(pk.iter().map(|p| (1, p.clone())));
        let out = collect(&mut asm, &feed);
        assert_eq!(out.len(), 1);
        assert_eq!(asm.stats.packets_dup, 4);
        assert_eq!(asm.stats.legs[1].used, 0);
    }

    #[test]
    fn interlaced_fields_interleave_into_one_frame() {
        let f = fmt(true);
        let ft = f.field_ticks();
        assert_eq!(ft, 1800);
        let mut asm = Assembler::new(f);
        let mut feed = Vec::new();
        let mut seq = 0;
        for (field, ts) in [(false, 9000u32), (true, 9000 + ft)] {
            for row in 0..2u16 {
                let d = vec![if field { 0xBB } else { 0xAA }; 20];
                let srd = Srd { length: 20, field, row, offset: 0 };
                feed.push((0, packet(seq, ts, field && row == 1, 7, &[(srd, &d)])));
                seq += 1;
            }
        }
        let out = collect(&mut asm, &feed);
        assert_eq!(out.len(), 1);
        assert!(out[0].1);
        assert_eq!(out[0].0, 9000);
        let lines: Vec<u8> = (0..4).map(|l| out[0].2[l * 20]).collect();
        assert_eq!(lines, vec![0xAA, 0xBB, 0xAA, 0xBB]);
    }

    #[test]
    fn partial_line_offsets_use_pgroups() {
        let mut asm = Assembler::new(fmt(false));
        let mut feed = Vec::new();
        let mut seq = 0;
        for row in 0..4u16 {
            // Two halves per line: pixels 0..4 (10 bytes) and 4..8.
            for (off, b) in [(0u16, 1u8), (4, 2)] {
                let srd = Srd { length: 10, field: false, row, offset: off };
                feed.push((0, packet(seq, 77, false, 7, &[(srd, &[b; 10])])));
                seq += 1;
            }
        }
        let out = collect(&mut asm, &feed);
        assert_eq!(out.len(), 1);
        assert_eq!(&out[0].2[0..20], &[[1u8; 10], [2u8; 10]].concat()[..]);
    }

    #[test]
    fn out_of_range_srd_is_rejected_not_written() {
        let mut asm = Assembler::new(fmt(false));
        let srd = Srd { length: 20, field: false, row: 9, offset: 0 };
        asm.push(0, &packet(0, 1, false, 7, &[(srd, &[1; 20])]), &mut |_| {});
        let srd = Srd { length: 20, field: false, row: 0, offset: 2 };
        asm.push(0, &packet(1, 1, false, 7, &[(srd, &[1; 20])]), &mut |_| {});
        assert_eq!(asm.stats.packets_bad, 2);
    }

    #[test]
    fn seq_window_handles_wrap_and_restart() {
        let mut w = SeqWindow::new();
        assert_eq!(w.check(u32::MAX - 1), Seen::New);
        assert_eq!(w.check(u32::MAX), Seen::New);
        assert_eq!(w.check(0), Seen::New);
        assert_eq!(w.check(u32::MAX), Seen::Dup);
        assert_eq!(w.check(1_000_000), Seen::New);
        for i in 0..256 {
            assert_eq!(w.check(10 + i), Seen::Stale);
        }
        assert_eq!(w.check(500), Seen::Restarted);
        assert_eq!(w.check(500), Seen::Dup);
        assert_eq!(w.check(501), Seen::New);
    }

    #[test]
    fn ssrc_change_resets() {
        let mut asm = Assembler::new(fmt(false));
        let pk = frame_packets(0, 1000, 4);
        let mut out = 0;
        for p in &pk[..2] {
            asm.push(0, p, &mut |_| out += 1);
        }
        // Same seq numbers from a new sender must not be treated as duplicates.
        let mut other = frame_packets(0, 50, 4);
        for p in other.iter_mut() {
            p[8..12].copy_from_slice(&99u32.to_be_bytes());
        }
        for p in &other {
            asm.push(0, p, &mut |_| out += 1);
        }
        assert_eq!(asm.stats.resets, 1);
        assert_eq!(asm.stats.packets_dup, 0);
        // The partial first frame (joined mid-frame) is dropped, not shown.
        assert_eq!(out, 1, "only the new complete frame");
        assert_eq!(asm.stats.frames_joined_partial, 1);
        assert_eq!(asm.stats.frames_incomplete, 0);
    }
}
