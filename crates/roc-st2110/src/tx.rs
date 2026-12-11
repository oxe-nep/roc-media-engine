//! ST 2110 transmit: packetizers (2110-20 video, 2110-30 audio) with their
//! wire schedule, and the DPDK thread that sends them on both 2022-7 legs.
//!
//! Timing follows ST 2110-10/-21: media time is TAI (the NIC clock, which
//! ptp4l keeps on PTP), frame k starts at k × frame period since the epoch,
//! its RTP timestamp is that instant at 90 kHz, and its packets leave evenly
//! spread over the active lines (Type N, gapped: TRO_default + i × TRS). With
//! mlx5 `tx_pp` every packet carries its send time and the NIC releases it
//! then; the thread only has to stay a little ahead.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::Serialize;

use crate::format::VideoFormat;

/// RTP payload bytes per video packet at most (keeps frames < 1300 B).
const MAX_VIDEO_PAYLOAD: usize = 1200;
/// Bytes before the RTP header: Ethernet 14 + IPv4 20 + UDP 8.
pub const HDR_LEN: usize = 42;
/// RTP fixed header + 2110-20 extended sequence number + one SRD header.
const VIDEO_RTP_HDR: usize = 12 + 2 + 6;
/// 2110-30 packet time and samples per packet at 48 kHz.
pub const AUDIO_PTIME_NS: u64 = 125_000;
pub const AUDIO_SAMPLES: u64 = 6;
/// DSCP for media (AF41).
const DSCP: u8 = 34;

/// A frame's bytes (rows at the format's stride), shared without copying.
pub type FrameRef = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// Where a stream's video frames come from. `next_frame` is called once per
/// frame period from the transmit thread and must not block.
pub trait VideoSource: Send {
    /// The next frame (rows at the format's stride), or `None` to repeat the last.
    fn next_frame(&mut self) -> Option<FrameRef>;
}

/// Where a stream's audio comes from: fill `out` (interleaved L24 big-endian)
/// with the samples starting at `first_sample` (48 kHz ticks since the TAI epoch).
pub trait AudioSource: Send {
    fn fill(&mut self, first_sample: u64, out: &mut [u8]);
}

/// Drop a frame the transmit thread is done with on a helper thread.
///
/// Dropping the last reference can free the frame's memory (a 5 MB buffer
/// whose pool is full, or one GStreamer allocated). Unmapping memory makes
/// the kernel flush the TLB on every CPU the process runs on and wait for all
/// of them: up to ~1 ms on a 128-CPU host, longer than the send lead, so the
/// NIC got packets after their send time (mlx5 `tx_pp_timestamp_past_errors`).
fn reap(f: FrameRef) {
    use std::sync::mpsc::{sync_channel, SyncSender};
    use std::sync::OnceLock;
    static REAPER: OnceLock<Option<SyncSender<FrameRef>>> = OnceLock::new();
    let tx = REAPER.get_or_init(|| {
        let (tx, rx) = sync_channel::<FrameRef>(64);
        std::thread::Builder::new()
            .name("st2110-reaper".into())
            .spawn(move || {
                crate::recorder::run_off_reserved_cpus();
                for f in rx {
                    drop(f);
                }
            })
            .ok()
            .map(|_| tx)
    });
    if let Some(tx) = tx {
        // Full (never expected) or no thread: the frame drops here after all.
        let _ = tx.try_send(f);
    }
}

/// Frames handed from a producer thread (GStreamer) to the transmit thread.
/// Holds a few frames so production jitter does not show as repeats.
#[derive(Clone, Default)]
pub struct FrameQueue {
    inner: Arc<Mutex<FrameQueueInner>>,
}

#[derive(Default)]
struct FrameQueueInner {
    frames: VecDeque<FrameRef>,
    dropped: u64,
    pushed: u64,
    latest: Option<FrameRef>,
}

impl FrameQueue {
    const DEPTH: usize = 3;

    pub fn push(&self, f: FrameRef) {
        // Frames this replaces are dropped after the lock is released: freeing
        // one can take ~1 ms (TLB shootdown), and the transmit thread takes
        // this lock for every frame.
        let (_old_latest, _old_front);
        {
            let mut q = self.inner.lock();
            q.pushed += 1;
            _old_latest = q.latest.replace(f.clone());
            _old_front = if q.frames.len() >= Self::DEPTH {
                q.dropped += 1;
                q.frames.pop_front()
            } else {
                None
            };
            q.frames.push_back(f);
        }
    }

    /// The newest frame produced (for snapshots).
    pub fn latest(&self) -> Option<FrameRef> {
        self.inner.lock().latest.clone()
    }

    /// Frames waiting.
    pub fn len(&self) -> usize {
        self.inner.lock().frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Same underlying queue.
    pub fn same(&self, other: &FrameQueue) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// (frames produced, frames dropped because the queue was full).
    pub fn counts(&self) -> (u64, u64) {
        let q = self.inner.lock();
        (q.pushed, q.dropped)
    }
}

impl VideoSource for FrameQueue {
    fn next_frame(&mut self) -> Option<FrameRef> {
        self.inner.lock().frames.pop_front()
    }
}

/// 1 kHz sine at −18 dBFS on every channel, phase-locked to TAI.
pub struct ToneSource {
    channels: usize,
    table: [[u8; 3]; 48],
}

impl ToneSource {
    pub fn new(channels: u16) -> Self {
        let amp = 8_388_607.0 * 10f64.powf(-18.0 / 20.0);
        let mut table = [[0u8; 3]; 48];
        for (i, t) in table.iter_mut().enumerate() {
            let v = (amp * (2.0 * std::f64::consts::PI * i as f64 / 48.0).sin()).round() as i32;
            let b = v.to_be_bytes();
            *t = [b[1], b[2], b[3]];
        }
        ToneSource { channels: channels as usize, table }
    }
}

impl AudioSource for ToneSource {
    fn fill(&mut self, first_sample: u64, out: &mut [u8]) {
        for (n, frame) in out.chunks_exact_mut(self.channels * 3).enumerate() {
            let s = self.table[((first_sample + n as u64) % 48) as usize];
            for ch in frame.chunks_exact_mut(3) {
                ch.copy_from_slice(&s);
            }
        }
    }
}

/// UYVP (10-bit) or UYVY (8-bit) black frame at the format's stride.
pub fn black_frame(fmt: &VideoFormat) -> FrameRef {
    let pg: Vec<u8> = match fmt.depth {
        8 => vec![0x80, 0x10, 0x80, 0x10],
        _ => {
            // Cb Y0 Cr Y1 = 512 64 512 64, 10 bits each, big-endian packed.
            let bits: u64 = (512u64 << 30) | (64 << 20) | (512 << 10) | 64;
            bits.to_be_bytes()[3..8].to_vec()
        }
    };
    let mut row = Vec::with_capacity(fmt.stride());
    while row.len() + pg.len() <= fmt.line_bytes() {
        row.extend_from_slice(&pg);
    }
    row.resize(fmt.stride(), 0);
    let mut f = Vec::with_capacity(fmt.frame_bytes());
    for _ in 0..fmt.height {
        f.extend_from_slice(&row);
    }
    Arc::new(f)
}

fn rtp_header(out: &mut [u8], marker: bool, pt: u8, seq: u16, ts: u32, ssrc: u32) {
    out[0] = 0x80;
    out[1] = pt | if marker { 0x80 } else { 0 };
    out[2..4].copy_from_slice(&seq.to_be_bytes());
    out[4..8].copy_from_slice(&ts.to_be_bytes());
    out[8..12].copy_from_slice(&ssrc.to_be_bytes());
}

/// One packet's slice of a line.
#[derive(Clone, Copy, Debug)]
struct Segment {
    /// First pixel.
    offset_px: u16,
    byte_offset: usize,
    len: usize,
}

/// ST 2110-20 packetizer (GPM, one SRD per packet, packets never cross
/// lines) with the 2110-21 Type N schedule. It works in units: frames for
/// progressive, fields for interlaced (field 1 = even lines, F = 0; each
/// field has its own RTP timestamp and marker).
pub struct VideoPacketizer {
    fmt: VideoFormat,
    ssrc: u32,
    pt: u8,
    segments: Vec<Segment>,
    /// Units per frame: 1, or 2 for interlaced.
    fpu: u64,
    /// Lines per unit.
    unit_lines: u32,
    /// Packets per unit.
    npackets: u32,
    /// TRO as a fraction of the frame, with the frame's total line count as denominator.
    tro: (u128, u128),
    seq: u32,
    /// Current unit index since the TAI epoch, and packet within it.
    frame: u64,
    pkt: u32,
    data: FrameRef,
    pub frames: u64,
    pub repeated: u64,
    pub skipped_frames: u64,
}

impl VideoPacketizer {
    pub fn new(fmt: VideoFormat, ssrc: u32, pt: u8) -> Result<Self, String> {
        let fpu: u64 = if fmt.interlaced { 2 } else { 1 };
        if fmt.interlaced && fmt.height % 2 != 0 {
            return Err("interlaced height must be even".into());
        }
        let unit_lines = fmt.height / fpu as u32;
        // ST 2110-21 gapped timing: TRO_DEFAULT and total lines of the raster.
        let tro = match (fmt.height, fmt.interlaced) {
            (2160, false) => (86u128, 2250u128),
            (1080, false) => (43, 1125),
            (1080, true) => (22, 1125),
            (720, false) => (28, 750),
            (h, i) => return Err(format!("no ST 2110-21 timing for {h}{} senders", if i { "i" } else { "p" })),
        };
        let (pg_bytes, pg_px) = fmt.pgroup();
        let line = fmt.line_bytes();
        let pgroups = line / pg_bytes;
        let n = line.div_ceil(MAX_VIDEO_PAYLOAD);
        let per = pgroups.div_ceil(n);
        let mut segments = Vec::new();
        let mut pg = 0;
        while pg < pgroups {
            let count = per.min(pgroups - pg);
            segments.push(Segment { offset_px: (pg * pg_px) as u16, byte_offset: pg * pg_bytes, len: count * pg_bytes });
            pg += count;
        }
        let npackets = segments.len() as u32 * unit_lines;
        let data = black_frame(&fmt);
        Ok(VideoPacketizer {
            fmt,
            ssrc,
            pt,
            segments,
            fpu,
            unit_lines,
            npackets,
            tro,
            seq: 0,
            frame: 0,
            pkt: 0,
            data,
            frames: 0,
            repeated: 0,
            skipped_frames: 0,
        })
    }

    pub fn packets_per_frame(&self) -> u32 {
        self.npackets
    }

    /// TRS: time between packets within the active part of a unit, ns.
    pub fn packet_spacing_ns(&self) -> f64 {
        let t_frame = 1e9 * self.fmt.rate_den as f64 / self.fmt.rate_num as f64;
        t_frame * self.unit_lines as f64 / (self.tro.1 as f64 * self.npackets as f64)
    }

    /// The largest RTP packet (header + payload), bytes.
    pub fn max_packet_len(&self) -> usize {
        VIDEO_RTP_HDR + self.segments.iter().map(|s| s.len).max().unwrap_or(0)
    }

    /// The next packet is the first of a frame (or field).
    pub fn at_unit_start(&self) -> bool {
        self.pkt == 0
    }

    pub fn format(&self) -> &VideoFormat {
        &self.fmt
    }

    /// Start of unit `k`, TAI ns (exact for fractional rates too).
    fn frame_start(&self, k: u64) -> u64 {
        (k as u128 * 1_000_000_000 * self.fmt.rate_den as u128 / (self.fmt.rate_num as u128 * self.fpu as u128)) as u64
    }

    /// Send time of packet `i` of unit `k`: unit start + TRO_default + i × TRS
    /// (ST 2110-21 gapped; 1080p: TRO = 43/1125 Tframe, active 1080/1125;
    /// 1080i: TRO = 22/1125 Tframe per field, 540 active lines per field;
    /// 720p: 28/750 and 720/750; 2160p: 86/2250 and 2160/2250).
    fn packet_time(&self, k: u64, i: u32) -> u64 {
        let (tro_num, tro_den) = self.tro;
        let act = self.unit_lines as u128;
        let num = self.fmt.rate_num as u128;
        let den = self.fmt.rate_den as u128;
        let n = self.npackets as u128;
        let f = self.fpu as u128;
        // t = Tframe × (k/f + TRO + i × act/(tro_den × N)), Tframe = 1e9·den/num
        let x = k as u128 * tro_den * n + tro_num * n * f + i as u128 * act * f;
        (x * 1_000_000_000 * den / (num * tro_den * n * f)) as u64
    }

    /// Start with the first unit whose first packet is after `t` (TAI ns);
    /// interlaced starts on a first field.
    pub fn start_after(&mut self, t: u64) {
        let period = self.frame_start(1).max(1);
        let mut k = t / period;
        while self.packet_time(k, 0) <= t || k % self.fpu != 0 {
            k += 1;
        }
        self.frame = k;
        self.pkt = 0;
    }

    pub fn next_time(&self) -> u64 {
        self.packet_time(self.frame, self.pkt)
    }

    /// Skip whole frames until the next packet is after `t` (we fell behind).
    pub fn resync_after(&mut self, t: u64) {
        let before = self.frame;
        self.start_after(t);
        self.skipped_frames += self.frame.saturating_sub(before);
    }

    /// RTP + payload of the next packet into `out` (≥ 1500 bytes); returns its
    /// length and advances. Takes a new frame from `src` at each frame start.
    pub fn write_next(&mut self, out: &mut [u8], src: &mut dyn VideoSource) -> usize {
        let field = self.frame % self.fpu;
        if self.pkt == 0 && field == 0 {
            match src.next_frame() {
                Some(f) if (*f).as_ref().len() >= self.fmt.stride() * self.fmt.height as usize => {
                    reap(std::mem::replace(&mut self.data, f));
                }
                _ => self.repeated += u64::from(self.frames > 0),
            }
        }
        let per_line = self.segments.len() as u32;
        let row = self.pkt / per_line;
        let seg = self.segments[(self.pkt % per_line) as usize];
        let last = self.pkt + 1 == self.npackets;
        let ts = (self.frame as u128 * 90_000 * self.fmt.rate_den as u128
            / (self.fmt.rate_num as u128 * self.fpu as u128)) as u32;
        rtp_header(out, last, self.pt, self.seq as u16, ts, self.ssrc);
        out[12..14].copy_from_slice(&((self.seq >> 16) as u16).to_be_bytes());
        out[14..16].copy_from_slice(&(seg.len as u16).to_be_bytes());
        out[16..18].copy_from_slice(&(((field as u16) << 15) | (row as u16 & 0x7fff)).to_be_bytes());
        out[18..20].copy_from_slice(&(seg.offset_px & 0x7fff).to_be_bytes());
        let line = row as usize * self.fpu as usize + field as usize;
        let src_off = line * self.fmt.stride() + seg.byte_offset;
        let data: &[u8] = (*self.data).as_ref();
        out[VIDEO_RTP_HDR..VIDEO_RTP_HDR + seg.len].copy_from_slice(&data[src_off..src_off + seg.len]);

        self.seq = self.seq.wrapping_add(1);
        self.pkt += 1;
        if last {
            self.pkt = 0;
            self.frame += 1;
            if field + 1 == self.fpu {
                self.frames += 1;
            }
        }
        VIDEO_RTP_HDR + seg.len
    }
}

/// ST 2110-30 packetizer: 125 µs packets, each sent once its samples exist.
pub struct AudioPacketizer {
    channels: usize,
    ssrc: u32,
    pt: u8,
    seq: u16,
    /// Packet index since the TAI epoch.
    packet: u64,
    pub packets: u64,
    pub skipped: u64,
}

impl AudioPacketizer {
    pub fn new(channels: u16, ssrc: u32, pt: u8) -> Self {
        AudioPacketizer { channels: channels as usize, ssrc, pt, seq: 0, packet: 0, packets: 0, skipped: 0 }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn payload_len(&self) -> usize {
        self.channels * 3 * AUDIO_SAMPLES as usize
    }

    pub fn start_after(&mut self, t: u64) {
        self.packet = t / AUDIO_PTIME_NS;
    }

    /// Packet p carries samples [6p, 6p+6) and leaves at the end of them.
    pub fn next_time(&self) -> u64 {
        (self.packet + 1) * AUDIO_PTIME_NS
    }

    pub fn resync_after(&mut self, t: u64) {
        let before = self.packet;
        self.start_after(t);
        self.skipped += self.packet.saturating_sub(before);
    }

    pub fn write_next(&mut self, out: &mut [u8], src: &mut dyn AudioSource) -> usize {
        let first = self.packet * AUDIO_SAMPLES;
        rtp_header(out, false, self.pt, self.seq, first as u32, self.ssrc);
        let len = self.payload_len();
        src.fill(first, &mut out[12..12 + len]);
        self.seq = self.seq.wrapping_add(1);
        self.packet += 1;
        self.packets += 1;
        12 + len
    }
}

/// Ethernet/IPv4/UDP header template for one leg; [`finish_header`] sets lengths.
pub fn leg_header(src_mac: [u8; 6], src: Ipv4Addr, group: Ipv4Addr, sport: u16, dport: u16) -> [u8; HDR_LEN] {
    let mut h = [0u8; HDR_LEN];
    let g = group.octets();
    h[0..6].copy_from_slice(&[0x01, 0x00, 0x5e, g[1] & 0x7f, g[2], g[3]]);
    h[6..12].copy_from_slice(&src_mac);
    h[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    h[14] = 0x45;
    h[15] = DSCP << 2;
    h[20..22].copy_from_slice(&0x4000u16.to_be_bytes()); // DF
    h[22] = 64; // TTL: the fabric routes multicast
    h[23] = 17; // UDP
    h[26..30].copy_from_slice(&src.octets());
    h[30..34].copy_from_slice(&g);
    h[34..36].copy_from_slice(&sport.to_be_bytes());
    h[36..38].copy_from_slice(&dport.to_be_bytes());
    h
}

/// Set IP total length + checksum and UDP length for `rtp_len` bytes of RTP.
pub fn finish_header(h: &mut [u8], rtp_len: usize) {
    let udp_len = (8 + rtp_len) as u16;
    h[16..18].copy_from_slice(&(20 + udp_len).to_be_bytes());
    h[24..26].copy_from_slice(&[0, 0]);
    let mut sum: u32 = 0;
    for w in h[14..34].chunks_exact(2) {
        sum += u16::from_be_bytes([w[0], w[1]]) as u32;
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    h[24..26].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    h[38..40].copy_from_slice(&udp_len.to_be_bytes());
    h[40..42].copy_from_slice(&[0, 0]); // UDP checksum optional over IPv4
}

/// What a sender stream sends: its packetizer and where the essence comes from.
pub enum Media {
    Video(VideoPacketizer, Box<dyn VideoSource>),
    Audio(AudioPacketizer, Box<dyn AudioSource>),
}

impl Media {
    /// Rate for a hardware rate limit, Mbps, rounded up: one packet per TRS
    /// (Ethernet frame incl. FCS), plus `margin` (0.01 = 1 %). Video only.
    pub fn rate_limit_mbps(&self, margin: f64) -> Option<u32> {
        match self {
            Media::Video(pk, _) => {
                let bits = ((HDR_LEN + pk.max_packet_len() + 4) * 8) as f64;
                Some((bits / pk.packet_spacing_ns() * 1000.0 * (1.0 + margin)).ceil() as u32)
            }
            Media::Audio(..) => None,
        }
    }

    /// Packets per second (per leg), to spread streams over transmit threads.
    pub fn packet_rate(&self) -> u64 {
        match self {
            Media::Video(pk, _) => {
                let f = &pk.fmt;
                pk.npackets as u64 * pk.fpu * f.rate_num as u64 / f.rate_den.max(1) as u64
            }
            // 125 µs packets.
            Media::Audio(..) => 8000,
        }
    }
}

/// One leg of a sender stream: (source IP, group, source port, destination port).
pub type TxLegSpec = (Ipv4Addr, Ipv4Addr, u16, u16);

/// Everything the transmit path needs to start a sender stream.
pub struct TxStart {
    pub key: crate::stream::StreamKey,
    /// Index = leg (0 red, 1 blue); `None` = leg off.
    pub legs: Vec<Option<TxLegSpec>>,
    pub media: Media,
    pub status: Arc<Mutex<SendStatus>>,
    /// The source's own counts: (frames produced, dropped because it ran ahead).
    pub source_dropped: Option<Box<dyn Fn() -> (u64, u64) + Send>>,
}

/// Transmit status of one sender stream, for the API.
#[derive(Clone, Debug, Default, Serialize)]
pub struct SendStatus {
    pub running: bool,
    pub error: Option<String>,
    pub packets: u64,
    /// Video: frames sent / sent again because the source had no new one.
    pub frames: u64,
    pub repeated: u64,
    /// Frames the source made, and those never sent (it ran ahead).
    pub source_frames: u64,
    pub source_dropped: u64,
    /// Packets (audio) or frames (video) skipped because the thread fell behind.
    pub skipped: u64,
    /// Packets dropped because the TX queue stayed full.
    pub tx_dropped: u64,
    /// Per leg: packets handed to the NIC after their send time (the NIC
    /// then sends them at once, off their slot), and the worst lag in µs.
    pub leg_late: Vec<u64>,
    pub leg_late_max_us: Vec<u64>,
    /// Per leg: sends where the NIC queue did not take every packet.
    pub leg_queue_full: Vec<u64>,
    pub mbps: f64,
    pub legs: usize,
    /// Hardware rate limit on the queue (`rate` pacing), Mbps.
    pub rate_limit_mbps: Option<u32>,
}

#[cfg(feature = "dpdk")]
pub(crate) mod dpdk {
    //! The transmit thread: busy-loops over the active streams, building
    //! each due packet once and sending a copy on every leg, timestamped.

    use std::ffi::{c_int, c_void};
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::stream::StreamKey;

    type Mbuf = *mut c_void;

    extern "C" {
        fn roc_dpdk_tx_mbuf(mp: *mut c_void, len: u16, ts: u64, data: *mut *mut u8) -> Mbuf;
        fn roc_dpdk_tx(port: u16, queue: u16, bufs: *mut Mbuf, n: u16) -> u16;
        fn roc_dpdk_read_clock(port: u16, clock: *mut u64) -> c_int;
        fn roc_dpdk_free_bulk(bufs: *mut Mbuf, n: u32);
    }

    /// How far ahead of their send time packets are queued (hardware pacing).
    const LEAD_NS: u64 = 500_000;
    /// Behind by more than this: skip ahead instead of bursting late packets.
    const LATE_NS: u64 = 2_000_000;
    /// Rate pacing: how far after its time a packet may be handed to the NIC
    /// before it counts as late (frame starts are released at their time,
    /// so the pass that sends them always ends a little after; ~160 µs seen).
    const RATE_LATE_TOLERANCE_NS: u64 = 250_000;
    /// Packets built per stream per loop pass (fairness).
    const BURST: usize = 64;
    /// With hardware pacing, a stream is built only once this much of it is
    /// due, so each NIC burst carries ~10 video packets instead of 1–2 (the
    /// per-call cost of tx_burst dominated at 20+ senders a core).
    const MIN_BATCH_NS: u64 = 50_000;
    /// Pending packets per leg before giving up on a stuck queue.
    const MAX_PENDING: usize = 4096;
    const PUBLISH_EVERY: Duration = Duration::from_millis(500);

    pub struct Leg {
        pub port: u16,
        pub queue: u16,
        pub hdr: [u8; HDR_LEN],
        pending: Vec<Mbuf>,
        /// Send time of each pending packet, in the same order.
        pending_when: Vec<u64>,
        /// Send times of the packets queued this pass (checked against the clock after the pass).
        sent_when: Vec<u64>,
        late: u64,
        late_max_ns: u64,
        queue_full: u64,
        last_late_log: Option<Instant>,
    }

    impl Leg {
        pub fn new(port: u16, queue: u16, hdr: [u8; HDR_LEN]) -> Self {
            Leg {
                port,
                queue,
                hdr,
                pending: Vec::with_capacity(256),
                pending_when: Vec::with_capacity(256),
                sent_when: Vec::with_capacity(256),
                late: 0,
                late_max_ns: 0,
                queue_full: 0,
                last_late_log: None,
            }
        }
    }

    pub struct Active {
        pub key: StreamKey,
        pub legs: Vec<Leg>,
        pub media: Media,
        pub status: Arc<Mutex<SendStatus>>,
        /// The source's own (produced, dropped) counts, read when publishing.
        pub source_dropped: Option<Box<dyn Fn() -> (u64, u64) + Send>>,
        started: bool,
        packets: u64,
        bytes: u64,
        tx_dropped: u64,
        last_publish: Instant,
        bytes_at_publish: u64,
        /// Send time of the last packet handed to the NIC with a timestamp.
        last_timed: u64,
        /// The queue has a hardware rate limit: only frame starts are timed.
        pub rate_paced: bool,
    }

    impl Active {
        pub fn new(
            key: StreamKey,
            legs: Vec<Leg>,
            media: Media,
            status: Arc<Mutex<SendStatus>>,
            source_dropped: Option<Box<dyn Fn() -> (u64, u64) + Send>>,
        ) -> Self {
            Active {
                key,
                legs,
                media,
                status,
                source_dropped,
                started: false,
                packets: 0,
                bytes: 0,
                tx_dropped: 0,
                last_publish: Instant::now(),
                bytes_at_publish: 0,
                last_timed: 0,
                rate_paced: false,
            }
        }

        /// The next packet starts a frame (or field); always true for audio.
        fn at_unit_start(&self) -> bool {
            match &self.media {
                Media::Video(p, _) => p.at_unit_start(),
                Media::Audio(..) => true,
            }
        }

        fn next_time(&self) -> u64 {
            match &self.media {
                Media::Video(p, _) => p.next_time(),
                Media::Audio(p, _) => p.next_time(),
            }
        }

        fn start_after(&mut self, t: u64) {
            match &mut self.media {
                Media::Video(p, _) => p.start_after(t),
                Media::Audio(p, _) => p.start_after(t),
            }
        }

        fn resync_after(&mut self, t: u64) {
            match &mut self.media {
                Media::Video(p, _) => p.resync_after(t),
                Media::Audio(p, _) => p.resync_after(t),
            }
        }

        fn write_next(&mut self, out: &mut [u8]) -> usize {
            match &mut self.media {
                Media::Video(p, s) => p.write_next(out, s.as_mut()),
                Media::Audio(p, s) => p.write_next(out, s.as_mut()),
            }
        }

        fn publish(&mut self) {
            let dt = self.last_publish.elapsed().as_secs_f64();
            self.last_publish = Instant::now();
            let mut st = self.status.lock();
            st.running = true;
            st.packets = self.packets;
            st.tx_dropped = self.tx_dropped;
            st.legs = self.legs.len();
            st.leg_late = self.legs.iter().map(|l| l.late).collect();
            st.leg_late_max_us = self.legs.iter().map(|l| l.late_max_ns / 1000).collect();
            st.leg_queue_full = self.legs.iter().map(|l| l.queue_full).collect();
            if dt > 0.0 {
                st.mbps = ((self.bytes - self.bytes_at_publish) as f64 * 8.0 / dt / 1e6 * 10.0).round() / 10.0;
            }
            self.bytes_at_publish = self.bytes;
            match &self.media {
                Media::Video(p, _) => {
                    st.frames = p.frames;
                    st.repeated = p.repeated;
                    st.skipped = p.skipped_frames;
                }
                Media::Audio(p, _) => st.skipped = p.skipped,
            }
            if let Some(f) = &self.source_dropped {
                (st.source_frames, st.source_dropped) = f();
            }
        }

        /// Free whatever is still waiting to be queued.
        pub fn release(&mut self) {
            for leg in &mut self.legs {
                if !leg.pending.is_empty() {
                    unsafe { roc_dpdk_free_bulk(leg.pending.as_mut_ptr(), leg.pending.len() as u32) };
                    leg.pending.clear();
                    leg.pending_when.clear();
                }
            }
            self.status.lock().running = false;
        }
    }

    // The transmit thread owns these exclusively.
    unsafe impl Send for Active {}

    pub enum Cmd {
        Add(Box<Active>),
        Remove { key: StreamKey, reply: std::sync::mpsc::Sender<Option<Box<Active>>> },
    }

    /// Mempool handle, used only from the transmit thread.
    pub struct Pool(pub *mut c_void);
    unsafe impl Send for Pool {}

    /// CLOCK_MONOTONIC in ns, to line slow passes up with `perf -k CLOCK_MONOTONIC`.
    fn mono_ns() -> u64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: plain clock read into a local.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }

    /// CLOCK_MONOTONIC_RAW in ns (not slewed: a steady base for `ClockOffset`).
    fn mono_raw_ns() -> u64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: plain clock read into a local.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }

    /// NIC (PTP) time minus CLOCK_MONOTONIC_RAW, ns; `i64::MIN` until known.
    /// Without tx_pp the NIC clock is a PCI BAR read, and on ConnectX-6 Dx
    /// that read stalls the CPU ~3 ms every ~10 s: `run_clock` takes the
    /// stalls off the transmit threads, which read only the CPU clock.
    pub type ClockOffset = Arc<AtomicI64>;

    pub fn new_clock_offset() -> ClockOffset {
        Arc::new(AtomicI64::new(i64::MIN))
    }

    /// Keeps `offset` current (every 10 ms) until no transmit thread holds it.
    /// Samples whose read took over 20 µs are dropped (a stall: the midpoint
    /// would be off by up to half of it).
    pub fn run_clock(clock_port: u16, offset: ClockOffset) {
        const EVERY: Duration = Duration::from_millis(10);
        const MAX_READ_NS: u64 = 20_000;
        let (mut stalls, mut max_read, mut since) = (0u64, 0u64, Instant::now());
        while Arc::strong_count(&offset) > 1 {
            let mut c = 0u64;
            let m1 = mono_raw_ns();
            let rc = unsafe { roc_dpdk_read_clock(clock_port, &mut c) };
            let m2 = mono_raw_ns();
            let took = m2 - m1;
            max_read = max_read.max(took);
            if rc == 0 && c > 0 && took <= MAX_READ_NS {
                offset.store(c as i64 - ((m1 + m2) / 2) as i64, Ordering::Relaxed);
            } else {
                stalls += 1;
            }
            if since.elapsed() >= Duration::from_secs(600) {
                tracing::info!(slow_reads = stalls, max_read_us = max_read / 1000, "ST 2110 transmit: NIC clock reads (10 min)");
                (stalls, max_read, since) = (0, 0, Instant::now());
            }
            std::thread::sleep(EVERY);
        }
    }

    /// The thread body. `clock_port`: the port whose clock (PTP, TAI ns) is
    /// "now" and timestamps the packets; `hw` = the NIC paces (tx_pp).
    /// `clock`: without tx_pp, "now" is NIC time via this offset (rate
    /// pacing: frame starts are timed in software against PTP, the queue
    /// rate limit spaces the rest; on ConnectX-6 Dx a rate limit and
    /// wait-on-time scheduling cannot be combined).
    /// `busy_ns` adds up the time of passes that built or sent packets.
    /// `ts_gap`: see `St2110Config::tx_ts_gap_ns`.
    pub fn run(
        pool: Pool,
        clock_port: u16,
        hw: bool,
        clock: Option<ClockOffset>,
        ts_gap: u64,
        cmds: Receiver<Cmd>,
        busy_ns: Arc<AtomicU64>,
    ) {
        let nic_clock = hw || clock.is_some();
        let mut streams: Vec<Box<Active>> = Vec::new();
        let mut scratch = vec![0u8; 2048];
        let sys_tai = || {
            let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            d.as_nanos() as u64 + 37_000_000_000
        };
        let now = || {
            if !hw {
                if let Some(off) = clock.as_ref().map(|o| o.load(Ordering::Relaxed)).filter(|&o| o != i64::MIN) {
                    return (mono_raw_ns() as i64 + off) as u64;
                }
            }
            if nic_clock {
                let mut c = 0u64;
                if unsafe { roc_dpdk_read_clock(clock_port, &mut c) } == 0 && c > 0 {
                    return c;
                }
            }
            sys_tai()
        };
        if nic_clock {
            let (n, s) = (now(), sys_tai());
            tracing::info!(nic_minus_system_tai_us = (n as i64 - s as i64) / 1000, "ST 2110 transmit: NIC clock check");
        }
        // Built ahead: everything with tx_pp; without it only rate paced
        // streams (the queue spaces them; frame starts are held below).
        let lead_of = |s: &Active| if hw || s.rate_paced { LEAD_NS } else { 0 };
        let batch_of = |s: &Active| if hw || s.rate_paced { MIN_BATCH_NS } else { 0 };
        // Passes over 400 µs: logged at most every 10 s, with the count since.
        let mut slow_passes = 0u64;
        let mut last_slow_log: Option<Instant> = None;
        // Busy time, handed to `busy_ns` every few ms (not per pass).
        let mut busy_acc = 0u64;
        let mut busy_flush = Instant::now();

        loop {
            let cmd = if streams.is_empty() {
                match cmds.recv_timeout(Duration::from_millis(500)) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match cmds.try_recv() {
                    Ok(c) => Some(c),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => break,
                }
            };
            match cmd {
                Some(Cmd::Add(a)) => streams.push(a),
                Some(Cmd::Remove { key, reply }) => {
                    let s = streams.iter().position(|s| s.key == key).map(|i| streams.swap_remove(i));
                    let s = s.map(|mut s| {
                        s.release();
                        s
                    });
                    let _ = reply.send(s);
                }
                None => {}
            }

            // Where a slow pass spends its time: (µs, what) of the slowest part.
            let pass_start = Instant::now();
            let pass_mono = mono_ns();
            let t = now();
            let mut slowest: (u128, &'static str, Option<StreamKey>) = (pass_start.elapsed().as_micros(), "clock read", None);
            let mut worked = false;
            for s in streams.iter_mut() {
                let (lead, batch) = (lead_of(&**s), batch_of(&**s));
                // Rate paced without tx_pp: a frame (field) starts only at its time.
                let hold_starts = !hw && s.rate_paced;
                if !s.started {
                    s.start_after(t + lead);
                    s.started = true;
                }
                if s.next_time() + LATE_NS < t {
                    s.resync_after(t + lead);
                }
                // Nothing to build, send or publish: skip without reading the clock.
                let due = s.next_time() + batch <= t + lead && !(hold_starts && s.at_unit_start() && s.next_time() > t);
                if !due
                    && s.legs.iter().all(|l| l.pending.is_empty())
                    && pass_start.saturating_duration_since(s.last_publish) < PUBLISH_EVERY
                {
                    continue;
                }
                let part = Instant::now();
                let mut built = 0;
                while due && built < BURST && s.next_time() <= t + lead {
                    let when = s.next_time();
                    let unit_start = s.at_unit_start();
                    if hold_starts && unit_start && when > t {
                        break;
                    }
                    let len = s.write_next(&mut scratch);
                    let total = HDR_LEN + len;
                    // 0 = right behind the previous packet of this queue
                    // (or, rate paced, one rate interval after it).
                    let ts = if !hw {
                        0
                    } else if s.rate_paced {
                        if unit_start { when } else { 0 }
                    } else if ts_gap == 0 || when >= s.last_timed + ts_gap || when < s.last_timed {
                        s.last_timed = when;
                        when
                    } else {
                        0
                    };
                    for leg in s.legs.iter_mut() {
                        let mut data: *mut u8 = std::ptr::null_mut();
                        let m = unsafe { roc_dpdk_tx_mbuf(pool.0, total as u16, ts, &mut data) };
                        if m.is_null() {
                            s.tx_dropped += 1;
                            continue;
                        }
                        let pkt = unsafe { std::slice::from_raw_parts_mut(data, total) };
                        pkt[..HDR_LEN].copy_from_slice(&leg.hdr);
                        finish_header(&mut pkt[..HDR_LEN], len);
                        pkt[HDR_LEN..].copy_from_slice(&scratch[..len]);
                        leg.pending.push(m);
                        leg.pending_when.push(when);
                    }
                    s.packets += 1;
                    s.bytes += total as u64;
                    built += 1;
                }
                worked |= built > 0;
                let us = part.elapsed().as_micros();
                if us > slowest.0 {
                    slowest = (us, "build", Some(s.key));
                }
                let part = Instant::now();
                for leg in s.legs.iter_mut() {
                    if leg.pending.is_empty() {
                        continue;
                    }
                    worked = true;
                    let n = leg.pending.len().min(u16::MAX as usize) as u16;
                    let sent = unsafe { roc_dpdk_tx(leg.port, leg.queue, leg.pending.as_mut_ptr(), n) } as usize;
                    if sent < n as usize {
                        leg.queue_full += 1;
                    }
                    leg.pending.drain(..sent);
                    leg.sent_when.extend(leg.pending_when.drain(..sent));
                    if leg.pending.len() > MAX_PENDING {
                        let drop = leg.pending.len() - MAX_PENDING;
                        unsafe { roc_dpdk_free_bulk(leg.pending.as_mut_ptr(), drop as u32) };
                        leg.pending.drain(..drop);
                        leg.pending_when.drain(..drop);
                        s.tx_dropped += drop as u64;
                    }
                }
                let us = part.elapsed().as_micros();
                if us > slowest.0 {
                    slowest = (us, "send", Some(s.key));
                }
                if s.last_publish.elapsed() >= PUBLISH_EVERY {
                    let part = Instant::now();
                    s.publish();
                    let us = part.elapsed().as_micros();
                    if us > slowest.0 {
                        slowest = (us, "publish", Some(s.key));
                    }
                }
            }
            let pass = pass_start.elapsed();
            if worked {
                busy_acc += pass.as_nanos() as u64;
            }
            if busy_flush.elapsed() >= Duration::from_millis(10) {
                busy_ns.fetch_add(std::mem::take(&mut busy_acc), Ordering::Relaxed);
                busy_flush = Instant::now();
            }
            let pass_us = pass.as_micros();
            if pass_us > 400 {
                slow_passes += 1;
            }
            if pass_us > 400 && last_slow_log.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(10)) {
                last_slow_log = Some(Instant::now());
                tracing::warn!(
                    pass_us,
                    slow_passes_since_last_log = std::mem::take(&mut slow_passes),
                    mono_start_ns = pass_mono,
                    slowest_us = slowest.0,
                    slowest = slowest.1,
                    stream = ?slowest.2,
                    "ST 2110 transmit: slow pass"
                );
            }
            // Packets queued this pass whose send time had already passed
            // when the pass ended: the NIC counts these as timestamp_past.
            if nic_clock && worked {
                let t_end = now();
                for s in streams.iter_mut() {
                    // Software timed (no tx_pp, not rate paced): built at its
                    // time, so always "after" it; lateness shows as skips.
                    if !hw && !s.rate_paced {
                        s.legs.iter_mut().for_each(|l| l.sent_when.clear());
                        continue;
                    }
                    // Rate paced: a frame's first packet is held until its
                    // time, so it (and what follows in the pass) is always a
                    // little "after" it; only past the tolerance is it late.
                    // late_max_ns still shows the real worst lag.
                    let tol = if !hw && s.rate_paced { RATE_LATE_TOLERANCE_NS } else { 0 };
                    for (i, leg) in s.legs.iter_mut().enumerate() {
                        if leg.sent_when.is_empty() {
                            continue;
                        }
                        if leg.sent_when[0] < t_end {
                            leg.late_max_ns = leg.late_max_ns.max(t_end - leg.sent_when[0]);
                        }
                        let late = leg.sent_when.partition_point(|w| *w + tol < t_end);
                        if late > 0 {
                            let lag = t_end - leg.sent_when[0];
                            leg.late += late as u64;
                            if leg.last_late_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                                leg.last_late_log = Some(Instant::now());
                                tracing::debug!(
                                    stream = ?s.key,
                                    leg = i,
                                    port = leg.port,
                                    late,
                                    lag_us = lag / 1000,
                                    pass_us = t_end.saturating_sub(t) / 1000,
                                    "ST 2110 transmit: packets queued after their send time"
                                );
                            }
                        }
                        leg.sent_when.clear();
                    }
                }
            }
        }
        tracing::warn!("ST 2110 transmit thread stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt1080p50() -> VideoFormat {
        crate::format::parse_fmtp(
            "sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=50; depth=10; TCS=SDR; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN; ",
        )
        .unwrap()
    }

    struct Counting(u8);
    impl VideoSource for Counting {
        fn next_frame(&mut self) -> Option<FrameRef> {
            self.0 = self.0.wrapping_add(1);
            let f = fmt1080p50();
            Some(Arc::new(vec![self.0; f.frame_bytes()]))
        }
    }

    #[test]
    fn video_packets_reassemble_with_the_receiver() {
        let fmt = fmt1080p50();
        let mut p = VideoPacketizer::new(fmt.clone(), 0x1234, 96).unwrap();
        assert_eq!(p.packets_per_frame(), 4320);
        p.start_after(1_765_000_000_000_000_000);
        let mut src = Counting(0);
        let mut asm = crate::assembler::Assembler::new(fmt.clone());
        let mut frames = Vec::new();
        let mut buf = vec![0u8; 2048];
        for _ in 0..(4320 * 2 + 1) {
            let n = p.write_next(&mut buf, &mut src);
            assert!(n <= 1220);
            asm.push(0, &buf[..n], &mut |f| frames.push(f));
        }
        assert!(!frames.is_empty(), "assembler emitted no frame");
        let f = &frames[0];
        assert!(f.complete, "frame incomplete");
        assert_eq!(f.missing_bytes, 0);
        let d = f.buf.as_ref();
        assert!(d[0] == 1 || d[0] == 2);
        assert_eq!(d[fmt.frame_bytes() - fmt.stride()], d[0], "last row from the same frame");
        // The extra packet is the first of frame k+2: its timestamp is that frame's start at 90 kHz.
        let rtp = crate::rtp::parse_rtp(&buf[..1220]).unwrap();
        assert_eq!(rtp.timestamp, (p.frame as u128 * 1800) as u32, "frame-aligned 90 kHz timestamp");
    }

    #[test]
    fn timing_covers_known_rasters_only() {
        let f = |p: &str| crate::format::parse_fmtp(p).unwrap();
        let uhd = f("sampling=YCbCr-4:2:2; width=3840; height=2160; exactframerate=50; depth=10");
        let p = VideoPacketizer::new(uhd, 1, 96).unwrap();
        // 2160p50: the last packet leaves at TRO + 2160/2250 of the frame, inside it.
        let last = p.packet_time(0, p.npackets - 1);
        assert!(last < 20_000_000, "{last}");
        assert!(last > 20_000_000 * 2159 / 2250);
        let sd = f("sampling=YCbCr-4:2:2; width=720; height=576; exactframerate=25; depth=10; interlace");
        assert!(VideoPacketizer::new(sd, 1, 96).is_err());
    }

    /// A frame whose every line holds its own line number (first byte).
    struct LineNumbered(VideoFormat);

    impl VideoSource for LineNumbered {
        fn next_frame(&mut self) -> Option<FrameRef> {
            let st = self.0.stride();
            let mut v = vec![0u8; self.0.frame_bytes()];
            for (l, row) in v.chunks_mut(st).enumerate() {
                row.fill(l as u8);
            }
            Some(Arc::new(v))
        }
    }

    #[test]
    fn interlaced_fields_reassemble_with_the_receiver() {
        let fmt = crate::format::parse_fmtp(
            "sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=25; depth=10; interlace",
        )
        .unwrap();
        let mut p = VideoPacketizer::new(fmt.clone(), 0x1234, 96).unwrap();
        assert_eq!(p.packets_per_frame(), 2160, "per field");
        p.start_after(1_765_000_000_000_000_123);
        assert_eq!(p.frame % 2, 0, "starts on a first field");
        // Field 2 starts half a frame (20 ms) after field 1, both with TRO 22/1125.
        let k = p.frame;
        assert_eq!(p.packet_time(k, 0), k * 20_000_000 + 40_000_000 * 22 / 1125);
        assert_eq!(p.packet_time(k + 1, 0) - p.packet_time(k, 0), 20_000_000);
        let mut src = LineNumbered(fmt.clone());
        let mut asm = crate::assembler::Assembler::new(fmt.clone());
        let mut frames = Vec::new();
        let mut buf = vec![0u8; 2048];
        let mut markers = 0;
        for _ in 0..(2160 * 4 + 1) {
            let n = p.write_next(&mut buf, &mut src);
            let rtp = crate::rtp::parse_rtp(&buf[..n]).unwrap();
            markers += rtp.marker as u32;
            asm.push(0, &buf[..n], &mut |f| frames.push(f));
        }
        assert_eq!(markers, 4, "a marker per field");
        assert_eq!(p.frames, 2);
        let f = frames.first().expect("assembler emitted no frame");
        assert!(f.complete && f.missing_bytes == 0, "frame incomplete");
        let d = f.buf.as_ref();
        let st = fmt.stride();
        for l in [0usize, 1, 2, 3, 538, 539, 1078, 1079] {
            assert_eq!(d[l * st], l as u8, "line {l} back in place");
        }
    }

    #[test]
    fn packet_rate_counts_fields_once() {
        let p = fmt1080p50();
        let i = VideoFormat { rate_num: 25, interlaced: true, ..p.clone() };
        let rate = |f: &VideoFormat| {
            Media::Video(VideoPacketizer::new(f.clone(), 1, 96).unwrap(), Box::new(FrameQueue::default())).packet_rate()
        };
        // 4800 bytes a line: 4 packets of 1200, 1080 lines, 50 frames.
        assert_eq!(rate(&p), 4 * 1080 * 50);
        assert_eq!(rate(&i), rate(&p) / 2);
        assert_eq!(Media::Audio(AudioPacketizer::new(16, 1, 97), Box::new(ToneSource::new(16))).packet_rate(), 8000);
    }

    #[test]
    fn rate_limit_is_one_packet_per_trs() {
        let p = fmt1080p50();
        let i = VideoFormat { rate_num: 25, interlaced: true, ..p.clone() };
        let media = |f: &VideoFormat| Media::Video(VideoPacketizer::new(f.clone(), 1, 96).unwrap(), Box::new(FrameQueue::default()));
        let mp = media(&p);
        if let Media::Video(pk, _) = &mp {
            // 20 ms × 1080/1125 over 4320 packets.
            assert!((pk.packet_spacing_ns() - 4444.444).abs() < 0.01, "{}", pk.packet_spacing_ns());
            assert!(pk.at_unit_start());
        }
        // (42 + 20 + 1200 + 4 FCS) × 8 bits every 4.444 µs = 2278.8 Mbps.
        assert_eq!(mp.rate_limit_mbps(0.0), Some(2279));
        assert_eq!(mp.rate_limit_mbps(0.01), Some(2302));
        // Fields: half the packets, twice the spacing.
        assert_eq!(media(&i).rate_limit_mbps(0.0), Some(1140));
        assert_eq!(Media::Audio(AudioPacketizer::new(16, 1, 97), Box::new(ToneSource::new(16))).rate_limit_mbps(0.01), None);
    }

    #[test]
    fn type_n_schedule() {
        let mut p = VideoPacketizer::new(fmt1080p50(), 1, 96).unwrap();
        let k = 88_250_000_000u64; // some frame since the epoch
        let t0 = p.packet_time(k, 0);
        assert_eq!(t0, k * 20_000_000 + 20_000_000 * 43 / 1125);
        let tlast = p.packet_time(k, 4319);
        let trs = 20_000_000.0 * 1080.0 / 1125.0 / 4320.0;
        assert!(((tlast - t0) as f64 - 4319.0 * trs).abs() < 2.0);
        assert!(p.packet_time(k + 1, 0) > tlast);
        p.start_after(t0);
        assert_eq!(p.next_time(), p.packet_time(k + 1, 0));
        p.start_after(t0 - 1);
        assert_eq!(p.next_time(), t0);
    }

    #[test]
    fn audio_packets_are_125us_and_tai_locked() {
        let mut a = AudioPacketizer::new(16, 7, 97);
        a.start_after(1_000_000_062_500);
        assert_eq!(a.next_time(), 1_000_000_125_000);
        let mut buf = vec![0u8; 2048];
        let mut tone = ToneSource::new(16);
        let n = a.write_next(&mut buf, &mut tone);
        assert_eq!(n, 12 + 288);
        let rtp = crate::rtp::parse_rtp(&buf[..n]).unwrap();
        assert_eq!(rtp.timestamp, (1_000_000_000_000u64 / 125_000 * 6) as u32);
        assert_eq!(a.next_time(), 1_000_000_250_000);
        // Tone: sample 0 of a 48-sample period is zero, same on every channel.
        let first = (1_000_000_000_000u64 / 125_000 * 6) % 48;
        if first == 0 {
            assert_eq!(&buf[12..15], &[0, 0, 0]);
        }
        assert_eq!(&buf[12..15], &buf[15..18]);
    }

    #[test]
    fn header_checksum_and_multicast_mac() {
        let mut h = leg_header([2, 0, 0, 0, 0, 1], "192.0.2.42".parse().unwrap(), "239.129.1.101".parse().unwrap(), 5004, 20000);
        finish_header(&mut h, 1220);
        assert_eq!(&h[0..6], &[0x01, 0x00, 0x5e, 0x01, 0x01, 101]);
        let mut sum: u32 = 0;
        for w in h[14..34].chunks_exact(2) {
            sum += u16::from_be_bytes([w[0], w[1]]) as u32;
        }
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        assert_eq!(sum, 0xffff);
        assert_eq!(u16::from_be_bytes([h[16], h[17]]), 20 + 8 + 1220);
        assert_eq!(crate::rtp::udp_payload(&{
            let mut p = h.to_vec();
            p.extend(vec![0x80u8; 1220]);
            p
        }).map(|r| r.len()), Some(1220));
    }

    #[test]
    fn black_is_black() {
        let f = black_frame(&fmt1080p50());
        let f: &[u8] = (*f).as_ref();
        assert_eq!(&f[0..5], &[0x80, 0x04, 0x08, 0x00, 0x40]);
        assert_eq!(f.len(), fmt1080p50().frame_bytes());
    }
}
