//! Keeps the receive path in step with NMOS: every enabled video or audio
//! receiver with a routed leg becomes a stream; a changed route restarts it, a
//! disabled one stops it. Senders likewise: every enabled NMOS sender with an
//! enabled leg is sent, from its configured source.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use roc_config::{NmosConfig, St2110Config};
use roc_nmos::{ActiveReceiver, ActiveSender, Format, NmosNode};
use serde::Serialize;
use serde_json::{json, Value};

use crate::assembler::LEGS;
use crate::rx::{self, Rx, RxConfig};
use crate::stream::{
    AudioDepay, Depacketizer, Essence, Kind, LegSpec, StreamKey, StreamSpec, StreamStatus, VideoDepay,
};

struct Running {
    spec: StreamSpec,
    status: Arc<Mutex<StreamStatus>>,
}

struct Sending {
    sender: ActiveSender,
    status: Arc<Mutex<crate::tx::SendStatus>>,
    /// Owns the source pipeline, if any; dropped after the stream stops.
    #[cfg(feature = "gst")]
    _picture: Option<crate::gst_source::PictureSource>,
    #[cfg(feature = "gst")]
    _player: Option<crate::playback::Player>,
    #[cfg(feature = "gst")]
    _player_audio: Option<crate::playback::AudioGuard>,
    /// Pass-through tap on a receiver, removed when the stream stops.
    _tap: Option<crate::tap::TapGuard>,
    /// Multiviewer compositor, stopped when the stream stops.
    _mv: Option<crate::multiview::Multiview>,
    tc: Option<crate::tc_burn::TcBurn>,
    /// 1 fps JPEG of the output.
    #[cfg(feature = "gst")]
    _snapshot: Option<crate::gst_sink::TxSnapshot>,
}

static SENDER_FORMATS: std::sync::LazyLock<Mutex<std::collections::HashMap<u32, roc_nmos::senders::VideoMode>>> =
    std::sync::LazyLock::new(Default::default);

/// Set the video format of sender device `device` (one with a fixed format:
/// test, multiview, playback); `None` = back to the configured one. Applied
/// within a second (the stream restarts with the new SDP).
pub fn set_sender_format(device: u32, mode: Option<roc_nmos::senders::VideoMode>) {
    let mut m = SENDER_FORMATS.lock();
    match mode {
        Some(v) => m.insert(device, v),
        None => m.remove(&device),
    };
}

fn sender_format(device: u32) -> Option<roc_nmos::senders::VideoMode> {
    SENDER_FORMATS.lock().get(&device).copied()
}

/// What a sender plays out.
#[derive(Clone, Debug, PartialEq)]
enum SenderSource {
    Test,
    /// What ST 2110 receiver device N gets (channel N's input).
    Input(u32),
    /// Mosaic of inputs (grid, tiles and sound from the spec).
    Multiview(crate::multiview::MvSpec),
    /// Input N with time-of-day timecode burnt in.
    Tc(u32),
    /// Files from the media library.
    Playback,
    /// What module ID publishes on the media bus (e.g. an MXL source).
    Module(String),
}

/// Is `s` a valid sender source (`test`, `channel:N`, `tc:N`, `multiview`,
/// `playback`, `module:ID`)?
pub fn check_source(s: &str) -> Result<(), String> {
    parse_source(s).map(|_| ())
}

fn parse_source(s: &str) -> Result<SenderSource, String> {
    let s = s.trim();
    if s == "test" {
        return Ok(SenderSource::Test);
    }
    if let Some(rest) = s.strip_prefix("multiview") {
        return crate::multiview::MvSpec::parse(rest).map(SenderSource::Multiview);
    }
    if s == "playback" {
        return Ok(SenderSource::Playback);
    }
    if let Some(n) = s.strip_prefix("tc:") {
        return n.trim().parse().map(SenderSource::Tc).map_err(|_| format!("bad source `{s}`"));
    }
    if let Some(id) = s.strip_prefix("module:") {
        let id = id.trim();
        return if crate::module::valid_id(id) { Ok(SenderSource::Module(id.to_string())) } else { Err(format!("bad module id in `{s}`")) };
    }
    for prefix in ["channel:", "rx:", "input:"] {
        if let Some(n) = s.strip_prefix(prefix) {
            return n.trim().parse().map(SenderSource::Input).map_err(|_| format!("bad source `{s}`"));
        }
    }
    Err(format!("source `{s}` is not available (use `test`, `channel:N`, `tc:N`, `multiview[:N]`, `multiview:CxR:a,b,..[@A]`, `playback` or `module:ID`)"))
}

#[derive(Clone, Debug, Serialize)]
struct Failed {
    receiver_id: String,
    error: String,
}

pub struct Service {
    rx: Option<Rx>,
    init_error: Option<String>,
    snapshot_dir: Option<PathBuf>,
    running: Mutex<BTreeMap<StreamKey, Running>>,
    failed: Mutex<BTreeMap<StreamKey, Failed>>,
    node_label: String,
    /// Busy-polling receive/transmit cores other threads must stay off.
    busy_cpus: Vec<u32>,
    sending: Mutex<BTreeMap<StreamKey, Sending>>,
    send_failed: Mutex<BTreeMap<StreamKey, Failed>>,
}

fn sysfs(netdev: &str, leaf: &str) -> std::io::Result<String> {
    std::fs::read_to_string(format!("/sys/class/net/{netdev}/device/{leaf}")).map(|s| s.trim().to_string())
}

fn pci_of(netdev: &str) -> Result<String, String> {
    let link = std::fs::read_link(format!("/sys/class/net/{netdev}/device"))
        .map_err(|e| format!("{netdev}: no PCI device ({e})"))?;
    link.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("{netdev}: bad device link"))
}

fn rx_config(nmos: &NmosConfig, cfg: &St2110Config) -> Result<RxConfig, String> {
    let mut pci = Vec::new();
    for i in nmos.interfaces.iter().take(LEGS) {
        pci.push(pci_of(&i.netdev)?);
    }
    if pci.is_empty() {
        return Err("nmos.interfaces is empty".into());
    }
    let numa_node = nmos
        .interfaces
        .first()
        .and_then(|i| sysfs(&i.netdev, "numa_node").ok())
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|n| *n >= 0)
        .unwrap_or(0) as u32;
    let rx_cpus = if cfg.rx_cpus.is_empty() { vec![cfg.rx_cpu] } else { cfg.rx_cpus.clone() };
    // Recordings (ffmpeg) stay off the receive / transmit cores.
    crate::recorder::set_reserved_cpus(rx_cpus.iter().copied().chain(cfg.tx_cores()).collect());
    Ok(RxConfig {
        pci,
        numa_node,
        rx_cpus,
        socket_mem_mb: cfg.socket_mem_mb,
        queues: cfg.queues,
        igmp_join: cfg.igmp_join,
        eal_args: cfg.eal_args.clone(),
        tx_cpus: if nmos.senders.is_empty() { Vec::new() } else { cfg.tx_cores() },
        tx_queues: (nmos.senders.len() * 2) as u16,
        tx_pp_ns: cfg.tx_pp_ns,
        tx_ts_gap_ns: cfg.tx_ts_gap_ns,
        tx_rate_pacing: cfg.tx_pacing == roc_config::TxPacing::Rate,
        tx_rate_margin: cfg.tx_rate_margin_pct.clamp(0.0, 5.0) / 100.0,
        tx_devargs: cfg.tx_devargs.clone().filter(|d| !d.trim().is_empty()),
    })
}

fn kind_of(f: Format) -> Option<Kind> {
    match f {
        Format::Video => Some(Kind::Video),
        Format::Audio => Some(Kind::Audio),
        Format::Data => None,
    }
}

fn legs_of(r: &ActiveReceiver) -> Result<[Option<LegSpec>; LEGS], String> {
    let mut legs: [Option<LegSpec>; LEGS] = Default::default();
    for (i, lp) in r.conn.transport_params.iter().enumerate().take(LEGS) {
        if !lp.rtp_enabled {
            continue;
        }
        let Some(group) = lp.multicast_ip.as_deref() else { continue };
        let group: Ipv4Addr = group.parse().map_err(|_| format!("leg {i}: bad multicast_ip {group}"))?;
        if !group.is_multicast() {
            return Err(format!("leg {i}: {group} is not multicast (unicast receive not supported)"));
        }
        let source = match lp.source_ip.as_deref() {
            Some(s) => Some(s.parse::<Ipv4Addr>().map_err(|_| format!("leg {i}: bad source_ip {s}"))?),
            None => None,
        };
        let port = lp
            .destination_port
            .as_u64()
            .filter(|p| *p > 0 && *p <= 65535)
            .ok_or_else(|| format!("leg {i}: bad destination_port {}", lp.destination_port))? as u16;
        let interface_ip = lp
            .interface_ip
            .as_str()
            .and_then(|s| s.parse::<Ipv4Addr>().ok())
            .ok_or_else(|| format!("leg {i}: bad interface_ip {}", lp.interface_ip))?;
        legs[i] = Some(LegSpec { group, source, port, interface_ip });
    }
    if legs.iter().all(Option::is_none) {
        return Err("enabled but no leg has a multicast address".into());
    }
    Ok(legs)
}

/// What NMOS says should be running: (device, kind) → spec (or why it can't run).
fn desired(active: &[ActiveReceiver]) -> BTreeMap<StreamKey, Result<StreamSpec, Failed>> {
    let mut out = BTreeMap::new();
    for r in active {
        let Some(kind) = kind_of(r.format) else { continue };
        if !r.conn.master_enable {
            continue;
        }
        let spec = (|| {
            let legs = legs_of(r)?;
            let sdp = r.conn.transport_file.data.as_deref().ok_or("no SDP (transport_file) staged")?;
            let essence = match kind {
                Kind::Video => Essence::Video(crate::format::parse_sdp(sdp)?),
                Kind::Audio => Essence::Audio(crate::audio::parse_sdp(sdp)?),
            };
            Ok(StreamSpec { device: r.device, receiver_id: r.receiver_id.clone(), legs, essence })
        })();
        let spec = spec.map_err(|error: String| Failed { receiver_id: r.receiver_id.clone(), error });
        out.insert((r.device, kind), spec);
    }
    out
}

impl Service {
    /// Start DPDK (blocking; call from a blocking context) and return the service.
    fn init(nmos: &NmosConfig, cfg: &St2110Config, hls_dir: &Path) -> Service {
        let snapshot_dir = cfg.snapshots.then(|| hls_dir.join("st2110"));
        let (rx, init_error) = match rx_config(nmos, cfg).and_then(rx::start) {
            Ok(rx) => (Some(rx), None),
            Err(e) => {
                tracing::error!(error = %e, "ST 2110 receive path unavailable");
                (None, Some(e))
            }
        };
        if let Some(m) = &cfg.mxl {
            start_mxl(nmos, m);
        }
        if !nmos.senders.is_empty() && cfg.tx_cores().is_empty() {
            tracing::error!("nmos.senders configured but st2110.tx_cpus is not set: nothing will be sent");
        }
        Service {
            rx,
            init_error,
            snapshot_dir,
            running: Mutex::new(BTreeMap::new()),
            failed: Mutex::new(BTreeMap::new()),
            node_label: nmos.node_label.clone(),
            busy_cpus: {
                let mut c = if cfg.rx_cpus.is_empty() { vec![cfg.rx_cpu] } else { cfg.rx_cpus.clone() };
                c.extend(cfg.tx_cores());
                c
            },
            sending: Mutex::new(BTreeMap::new()),
            send_failed: Mutex::new(BTreeMap::new()),
        }
    }

    fn make_depay(&self, spec: &StreamSpec, status: Arc<Mutex<StreamStatus>>) -> Result<Box<dyn Depacketizer>, String> {
        match &spec.essence {
            Essence::Video(fmt) => {
                #[cfg(feature = "gst")]
                let sink: Box<dyn crate::stream::FrameSink> = {
                    let snap = self.snapshot_dir.as_ref().map(|d| d.join(format!("rx{}.jpg", spec.device)));
                    Box::new(
                        crate::gst_sink::GstSink::new(spec.device, fmt, snap.as_deref())
                            .map_err(|e| format!("{e:#}"))?,
                    )
                };
                #[cfg(not(feature = "gst"))]
                let sink: Box<dyn crate::stream::FrameSink> = {
                    let _ = &self.snapshot_dir;
                    Box::new(crate::stream::NullSink)
                };
                Ok(Box::new(VideoDepay::new(spec.device, fmt.clone(), sink, status)))
            }
            Essence::Audio(fmt) => {
                #[cfg(feature = "gst")]
                let sink: Box<dyn crate::stream::AudioSink> =
                    Box::new(crate::gst_sink::GstAudioSink::new(spec.device).map_err(|e| format!("{e:#}"))?);
                #[cfg(not(feature = "gst"))]
                let sink: Box<dyn crate::stream::AudioSink> = Box::new(crate::stream::NullSink);
                Ok(Box::new(AudioDepay::new(spec.device, fmt.clone(), sink, status)))
            }
        }
    }

    /// Bring running streams in line with NMOS. Blocking.
    fn reconcile(&self, active: &[ActiveReceiver]) {
        let want = desired(active);
        let Some(rx) = &self.rx else {
            let mut failed = self.failed.lock();
            failed.clear();
            for (key, w) in want {
                let receiver_id = match &w {
                    Ok(s) => s.receiver_id.clone(),
                    Err(f) => f.receiver_id.clone(),
                };
                let error = self.init_error.clone().unwrap_or_default();
                failed.insert(key, Failed { receiver_id, error });
            }
            return;
        };

        let mut running = self.running.lock();
        let mut failed = self.failed.lock();
        failed.retain(|key, _| want.contains_key(key));

        // Stop what is no longer wanted or has changed.
        let stale: Vec<StreamKey> = running
            .iter()
            .filter(|(key, r)| !matches!(want.get(key), Some(Ok(s)) if *s == r.spec))
            .map(|(key, _)| *key)
            .collect();
        for key in stale {
            rx.stop_stream(key);
            running.remove(&key);
        }

        for (key, w) in want {
            match w {
                Err(f) => {
                    if failed.get(&key).map(|x| &x.error) != Some(&f.error) {
                        tracing::warn!(device = key.0, kind = ?key.1, error = %f.error, "ST 2110: receiver not started");
                    }
                    failed.insert(key, f);
                }
                Ok(_) if running.contains_key(&key) => {}
                Ok(spec) => {
                    let status = Arc::new(Mutex::new(StreamStatus::default()));
                    let started = self
                        .make_depay(&spec, status.clone())
                        .and_then(|depay| rx.start_stream(spec.clone(), depay, status.clone()));
                    match started {
                        Ok(()) => {
                            failed.remove(&key);
                            running.insert(key, Running { spec, status });
                        }
                        Err(error) => {
                            tracing::error!(device = key.0, kind = ?key.1, %error, "ST 2110: receiver start failed");
                            if key.1 == Kind::Video {
                                roc_pipelines::publish_st2110_input(key.0, None);
                            }
                            failed.insert(key, Failed { receiver_id: spec.receiver_id, error });
                        }
                    }
                }
            }
        }
    }

    /// Build what a sender stream sends: packetizer + source.
    fn sender_media(&self, s: &ActiveSender) -> Result<(crate::tx::TxStart, Sending), String> {
        let kind = kind_of(s.format).ok_or("data senders are not supported")?;
        let key = (s.device, kind);
        let status = Arc::new(Mutex::new(crate::tx::SendStatus::default()));
        let source = parse_source(&s.cfg.source)?;
        #[cfg(feature = "gst")]
        let mut picture = None;
        #[cfg(feature = "gst")]
        let mut player = None;
        #[cfg(feature = "gst")]
        let mut player_audio = None;
        let mut tap = None;
        let mut mv = None;
        let mut tc = None;
        let mut snap_queue: Option<(crate::format::VideoFormat, crate::tx::FrameQueue)> = None;
        let mut source_dropped: Option<Box<dyn Fn() -> (u64, u64) + Send>> = None;
        let media = match kind {
            Kind::Video => {
                let fmt = crate::format::parse_sdp(&s.sdp)?;
                let pk = crate::tx::VideoPacketizer::new(fmt.clone(), s.ssrc, roc_nmos::senders::VIDEO_PT)?;
                if let SenderSource::Multiview(spec) = &source {
                    let (m, q) = crate::multiview::Multiview::start(spec, &fmt, self.busy_cpus.clone())?;
                    mv = Some(m);
                    snap_queue = Some((fmt.clone(), q.clone()));
                    let qd = q.clone();
                    source_dropped = Some(Box::new(move || qd.counts()));
                    crate::tx::Media::Video(pk, Box::new(q))
                } else if source == SenderSource::Playback {
                    #[cfg(feature = "gst")]
                    {
                        let (p, q) = crate::playback::Player::start(s.device, &fmt).map_err(|e| format!("{e:#}"))?;
                        player = Some(p);
                        snap_queue = Some((fmt.clone(), q.clone()));
                        let qd = q.clone();
                        source_dropped = Some(Box::new(move || qd.counts()));
                        crate::tx::Media::Video(pk, Box::new(q))
                    }
                    #[cfg(not(feature = "gst"))]
                    return Err("playback needs the gst feature".into());
                } else if let SenderSource::Tc(n) = source {
                    let (burn, q) = crate::tc_burn::TcBurn::start(s.device, n, &fmt)
                        .map_err(|e| format!("timecode inserter: {e}"))?;
                    tc = Some(burn);
                    snap_queue = Some((fmt.clone(), q.clone()));
                    let qd = q.clone();
                    source_dropped = Some(Box::new(move || qd.counts()));
                    crate::tx::Media::Video(pk, Box::new(q))
                } else if let SenderSource::Module(id) = &source {
                    let stream = crate::tap::StreamId::Module(id.clone());
                    let (q, guard) = crate::tap::subscribe_video(stream, &fmt, Some(s.device));
                    snap_queue = Some((fmt.clone(), q.clone()));
                    let qd = q.clone();
                    source_dropped = Some(Box::new(move || qd.counts()));
                    tap = Some(guard);
                    crate::tx::Media::Video(pk, Box::new(q))
                } else if let SenderSource::Input(n) = source {
                    let (q, guard) = crate::tap::tap_video_delayed(n, &fmt, s.device);
                    snap_queue = Some((fmt.clone(), q.clone()));
                    let qd = q.clone();
                    source_dropped = Some(Box::new(move || qd.counts()));
                    tap = Some(guard);
                    crate::tx::Media::Video(pk, Box::new(q))
                } else {
                #[cfg(feature = "gst")]
                let src: Box<dyn crate::tx::VideoSource> = {
                    let ident = s.cfg.ident.clone().unwrap_or_else(|| format!("{} TX {}", self.node_label, s.device));
                    let p = crate::gst_source::PictureSource::test_signal(s.device, &fmt, &ident)
                        .map_err(|e| format!("{e:#}"))?;
                    let q = p.queue.clone();
                    snap_queue = Some((fmt.clone(), q.clone()));
                    let qd = q.clone();
                    source_dropped = Some(Box::new(move || qd.counts()));
                    picture = Some(p);
                    Box::new(q)
                };
                #[cfg(not(feature = "gst"))]
                let src: Box<dyn crate::tx::VideoSource> = {
                    let _ = &self.node_label;
                    Box::new(crate::tx::FrameQueue::default())
                };
                crate::tx::Media::Video(pk, src)
                }
            }
            Kind::Audio => {
                let fmt = crate::audio::parse_sdp(&s.sdp)?;
                if fmt.bytes != 3 || fmt.ptime_us != Some(125) {
                    return Err(format!("only L24 125 µs audio can be sent (SDP says {})", fmt.describe()));
                }
                let pk = crate::tx::AudioPacketizer::new(fmt.channels as u16, s.ssrc, roc_nmos::senders::AUDIO_PT);
                let src: Box<dyn crate::tx::AudioSource> = match source {
                    SenderSource::Tc(n) => {
                        let (ring, guard) = crate::tap::tap_audio_following_tc(n, fmt.channels as u16);
                        tap = Some(guard);
                        Box::new(ring)
                    }
                    SenderSource::Input(n) => {
                        let (ring, guard) = crate::tap::tap_audio_delayed(n, fmt.channels as u16, s.device);
                        tap = Some(guard);
                        Box::new(ring)
                    }
                    SenderSource::Multiview(ref spec) => {
                        let (ring, guard) = crate::tap::tap_audio(spec.audio, fmt.channels as u16);
                        tap = Some(guard);
                        Box::new(ring)
                    }
                    SenderSource::Module(ref id) => {
                        let stream = crate::tap::StreamId::Module(id.clone());
                        let (ring, guard) = crate::tap::subscribe_audio(stream, fmt.channels as u16, Some(s.device));
                        tap = Some(guard);
                        Box::new(ring)
                    }
                    SenderSource::Test => Box::new(crate::tx::ToneSource::new(fmt.channels as u16)),
                    #[cfg(feature = "gst")]
                    SenderSource::Playback => {
                        let (ring, guard) = crate::playback::audio(s.device, fmt.channels as u16);
                        player_audio = Some(guard);
                        Box::new(ring)
                    }
                    #[cfg(not(feature = "gst"))]
                    SenderSource::Playback => Box::new(crate::tx::ToneSource::new(fmt.channels as u16)),
                };
                crate::tx::Media::Audio(pk, src)
            }
        };
        #[cfg(feature = "mxl")]
        let media = crate::mxl_out::tee(s.device, media);
        let _ = &mut source_dropped;
        #[cfg(feature = "gst")]
        let snapshot = match (&snap_queue, &self.snapshot_dir) {
            (Some((fmt, q)), Some(dir)) => {
                match crate::gst_sink::TxSnapshot::start(s.device, fmt, q.clone(), &dir.join(format!("tx{}.jpg", s.device))) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        tracing::warn!(device = s.device, error = %format!("{e:#}"), "ST 2110: sender snapshot unavailable");
                        None
                    }
                }
            }
            _ => None,
        };
        #[cfg(not(feature = "gst"))]
        let _ = &snap_queue;
        let start = crate::tx::TxStart { key, legs: s.legs.clone(), media, status: status.clone(), source_dropped };
        let sending = Sending {
            sender: s.clone(),
            status,
            #[cfg(feature = "gst")]
            _picture: picture,
            #[cfg(feature = "gst")]
            _player: player,
            #[cfg(feature = "gst")]
            _player_audio: player_audio,
            _tap: tap,
            _mv: mv,
            tc,
            #[cfg(feature = "gst")]
            _snapshot: snapshot,
        };
        Ok((start, sending))
    }

    /// Bring sender streams in line with NMOS. Blocking.
    fn reconcile_senders(&self, active: &[ActiveSender]) {
        let want: BTreeMap<StreamKey, &ActiveSender> = active
            .iter()
            .filter(|s| s.master_enable && s.legs.iter().any(Option::is_some))
            .filter_map(|s| kind_of(s.format).map(|k| ((s.device, k), s)))
            .collect();
        let mut sending = self.sending.lock();
        let mut failed = self.send_failed.lock();
        failed.retain(|k, _| want.contains_key(k));
        let Some(rx) = &self.rx else {
            for (key, s) in want {
                let error = self.init_error.clone().unwrap_or_default();
                failed.insert(key, Failed { receiver_id: s.sender_id.clone(), error });
            }
            return;
        };
        let stale: Vec<StreamKey> = sending
            .iter()
            .filter(|(k, r)| want.get(k).is_none_or(|s| **s != r.sender))
            .map(|(k, _)| *k)
            .collect();
        for key in stale {
            rx.stop_sender(key);
            sending.remove(&key);
        }
        for (key, s) in want {
            if sending.contains_key(&key) {
                continue;
            }
            match self.sender_media(s).and_then(|(start, run)| rx.start_sender(start).map(|_| run)) {
                Ok(run) => {
                    failed.remove(&key);
                    sending.insert(key, run);
                }
                Err(error) => {
                    if failed.get(&key).map(|f| &f.error) != Some(&error) {
                        tracing::error!(device = key.0, kind = ?key.1, %error, "ST 2110: sender not started");
                    }
                    failed.insert(key, Failed { receiver_id: s.sender_id.clone(), error });
                }
            }
        }
    }

    /// Video format of each running receiver (what NMOS activated).
    fn input_formats(&self) -> BTreeMap<u32, crate::format::VideoFormat> {
        self.running
            .lock()
            .values()
            .filter_map(|r| match &r.spec.essence {
                crate::stream::Essence::Video(v) => Some((r.spec.device, v.clone())),
                _ => None,
            })
            .collect()
    }

    /// Senders that play out an input (`channel:N`, `tc:N`) or a module
    /// (`module:ID`) take its video mode, so a 1080i50 source goes out as
    /// 1080i50. Only 10-bit sources are followed (senders are 10-bit).
    fn follow_inputs(&self, node: &NmosNode, senders: &[ActiveSender]) {
        let inputs = self.input_formats();
        for s in senders.iter().filter(|s| s.format == Format::Video) {
            // Sources that set the format: what they currently carry (None:
            // not known yet, keep the sender's format as it is).
            let followed = match parse_source(&s.cfg.source) {
                Ok(SenderSource::Input(n)) => Some(inputs.get(&n).cloned()),
                Ok(SenderSource::Tc(n)) => Some(inputs.get(&crate::tc_burn::input_or(n)).cloned()),
                Ok(SenderSource::Module(id)) => Some(crate::tap::stream_format(&crate::tap::StreamId::Module(id))),
                _ => None,
            };
            let Some(followed) = followed else {
                // Fixed format: set through the API, else the config, else 1080p50.
                let mode = sender_format(s.device)
                    .or_else(|| s.cfg.video_format.as_deref().and_then(roc_nmos::senders::VideoMode::parse))
                    .unwrap_or_default();
                if node.set_sender_video(s.device, mode) {
                    tracing::info!(sender = s.device, format = %mode.name(), "ST 2110 sender format set");
                }
                continue;
            };
            let Some(f) = followed.filter(|f| f.depth == 10) else { continue };
            let mode = roc_nmos::senders::VideoMode {
                width: f.width,
                height: f.height,
                rate_num: f.rate_num,
                rate_den: f.rate_den,
                interlaced: f.interlaced,
            };
            if node.set_sender_video(s.device, mode) {
                tracing::info!(sender = s.device, source = %s.cfg.source, format = %f.describe(), "ST 2110 sender follows its source");
            }
        }
    }

    pub fn status_json(&self) -> Value {
        let running = self.running.lock();
        let failed = self.failed.lock();
        let streams: Vec<Value> = running
            .iter()
            .map(|((dev, kind), r)| {
                let snapshot = match kind {
                    Kind::Video => self.snapshot_dir.as_ref().map(|_| format!("/hls/st2110/rx{dev}.jpg")),
                    Kind::Audio => None,
                };
                json!({
                    "device": dev,
                    "kind": kind,
                    "receiver_id": r.spec.receiver_id,
                    "format": r.spec.describe(),
                    "legs": r.spec.legs,
                    "channel_device": format!("ST 2110 ({dev})"),
                    "snapshot": snapshot,
                    "status": *r.status.lock(),
                })
            })
            .collect();
        let failed: Vec<Value> = failed
            .iter()
            .map(|((dev, kind), f)| json!({"device": dev, "kind": kind, "receiver_id": f.receiver_id, "error": f.error}))
            .collect();
        let senders: Vec<Value> = self
            .sending
            .lock()
            .iter()
            .map(|((dev, kind), r)| {
                json!({
                    "device": dev,
                    "kind": kind,
                    "sender_id": r.sender.sender_id,
                    "source": r.sender.cfg.source,
                    "timecode": r.tc.as_ref().and_then(|t| t.timecode.lock().clone()),
                    "snapshot": match kind {
                        Kind::Video => self.snapshot_dir.as_ref().map(|_| format!("/hls/st2110/tx{dev}.jpg")),
                        Kind::Audio => None,
                    },
                    "legs": r.sender.legs.iter().map(|l| l.map(|(src, g, sp, dp)| json!({
                        "source": src, "group": g, "source_port": sp, "port": dp,
                    }))).collect::<Vec<_>>(),
                    "status": *r.status.lock(),
                })
            })
            .collect();
        let send_failed: Vec<Value> = self
            .send_failed
            .lock()
            .iter()
            .map(|((dev, kind), f)| json!({"device": dev, "kind": kind, "sender_id": f.receiver_id, "error": f.error}))
            .collect();
        json!({
            "rx": self.rx.as_ref().map(|r| serde_json::to_value(&*r.status.lock()).unwrap_or(Value::Null)),
            "init_error": self.init_error,
            "streams": streams,
            "failed": failed,
            "senders": senders,
            "senders_failed": send_failed,
            "host_interfaces": crate::netif::host_interfaces(),
            "mxl": mxl_status(),
        })
    }
}

#[cfg(feature = "mxl")]
fn start_mxl(nmos: &NmosConfig, m: &roc_config::MxlConfig) {
    // Same seed as the NMOS ids, so flow ids are stable per host.
    let seed = nmos.id_seed.clone().unwrap_or_else(|| {
        std::fs::read_to_string("/etc/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "roc-media-engine".into())
    });
    crate::mxl_out::start(m, &seed, &nmos.node_label);
}

#[cfg(not(feature = "mxl"))]
fn start_mxl(_nmos: &NmosConfig, _m: &roc_config::MxlConfig) {
    tracing::warn!("st2110.mxl is set, but this build has no MXL support (--features mxl)");
}

#[cfg(feature = "mxl")]
fn mxl_status() -> Value {
    crate::mxl_out::status_json()
}

#[cfg(not(feature = "mxl"))]
fn mxl_status() -> Value {
    Value::Null
}

/// Start the receive path and follow NMOS. Returns once DPDK is up (or failed).
pub async fn start(
    node: Arc<NmosNode>,
    nmos: NmosConfig,
    cfg: St2110Config,
    hls_dir: PathBuf,
) -> Arc<Service> {
    let svc = tokio::task::spawn_blocking(move || Arc::new(Service::init(&nmos, &cfg, &hls_dir)))
        .await
        .expect("st2110 init task panicked");

    let mut changes = node.subscribe();
    let follow_node = node.clone();
    let s = svc.clone();
    tokio::spawn(async move {
        loop {
            let active = node.active_receivers();
            let senders = node.active_senders();
            let s2 = s.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || {
                s2.reconcile(&active);
                s2.reconcile_senders(&senders);
            })
            .await
            {
                tracing::error!(error = %e, "ST 2110 reconcile panicked");
            }
            if changes.changed().await.is_err() {
                break;
            }
        }
    });
    // Senders follow the format of the input they play out.
    let s = svc.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            every.tick().await;
            let senders = follow_node.active_senders();
            s.follow_inputs(&follow_node, &senders);
        }
    });
    svc
}

#[cfg(test)]
mod tests {
    use super::*;
    use roc_nmos::{Activation, LegParams, ReceiverConn, TransportFile};

    const VIDEO_SDP: &str = "v=0\r\nm=video 20000 RTP/AVP 96\r\na=fmtp:96 width=1920; height=1080; exactframerate=50; sampling=YCbCr-4:2:2; depth=10\r\n";
    const AUDIO_SDP: &str = "v=0\r\nm=audio 30000 RTP/AVP 97\r\na=ptime:0.125\r\na=rtpmap:97 L24/48000/16\r\n";

    fn recv(device: u32, format: Format, enable: bool, legs: &[(Option<&str>, bool)]) -> ActiveReceiver {
        let sdp = if format == Format::Audio { AUDIO_SDP } else { VIDEO_SDP };
        ActiveReceiver {
            receiver_id: format!("r{device}{format:?}"),
            device,
            format,
            conn: ReceiverConn {
                activation: Activation::default(),
                master_enable: enable,
                sender_id: None,
                transport_file: TransportFile { data: Some(sdp.into()), type_: Some("application/sdp".into()) },
                transport_params: legs
                    .iter()
                    .enumerate()
                    .map(|(i, (g, en))| LegParams {
                        destination_port: json!(20000),
                        interface_ip: json!(format!("192.0.2.{}", i + 1)),
                        multicast_ip: g.map(str::to_string),
                        rtp_enabled: *en,
                        source_ip: Some("198.51.100.7".into()),
                    })
                    .collect(),
            },
        }
    }

    #[test]
    fn enabled_video_and_audio_with_legs_are_wanted() {
        let active = vec![
            recv(1, Format::Video, true, &[(Some("239.1.1.1"), true), (Some("239.2.1.1"), true)]),
            recv(2, Format::Video, false, &[(Some("239.1.1.2"), true), (None, true)]),
            recv(1, Format::Audio, true, &[(Some("239.1.2.1"), true), (Some("239.2.2.1"), true)]),
            recv(3, Format::Data, true, &[(Some("239.1.1.3"), true), (None, true)]),
            recv(4, Format::Video, true, &[(Some("239.1.1.4"), false), (Some("239.2.1.4"), true)]),
            recv(5, Format::Video, true, &[(None, true), (None, true)]),
        ];
        let w = desired(&active);
        assert_eq!(
            w.keys().copied().collect::<Vec<_>>(),
            vec![(1, Kind::Video), (1, Kind::Audio), (4, Kind::Video), (5, Kind::Video)]
        );
        let v1 = w[&(1, Kind::Video)].as_ref().unwrap();
        assert!(v1.legs.iter().all(Option::is_some));
        assert!(matches!(&v1.essence, Essence::Video(f) if f.width == 1920));
        let a1 = w[&(1, Kind::Audio)].as_ref().unwrap();
        assert!(matches!(&a1.essence, Essence::Audio(f) if f.channels == 16 && f.bytes == 3));
        let s4 = w[&(4, Kind::Video)].as_ref().unwrap();
        assert!(s4.legs[0].is_none() && s4.legs[1].is_some());
        assert!(w[&(5, Kind::Video)].is_err());
    }

    #[test]
    fn unicast_is_rejected() {
        let w = desired(&[recv(1, Format::Video, true, &[(Some("192.0.2.50"), true), (None, true)])]);
        assert!(w[&(1, Kind::Video)].as_ref().unwrap_err().error.contains("not multicast"));
    }
}
