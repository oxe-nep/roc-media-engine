//! Receive thread. With the `dpdk` feature it owns EAL and both ports: one
//! queue per stream on each port, one flow rule per leg steering that leg's
//! group/source/port into the queue, and a busy-poll loop feeding the
//! assemblers. Without the feature, starting it returns an error.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use serde::Serialize;

use crate::assembler::{AsmStats, Frame, LEGS};
use crate::format::VideoFormat;

/// Where frames go (GStreamer bridge, or nothing).
pub trait FrameSink: Send {
    fn frame(&mut self, frame: Frame);
}

pub struct NullSink;

impl FrameSink for NullSink {
    fn frame(&mut self, _frame: Frame) {}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LegSpec {
    pub group: Ipv4Addr,
    pub source: Option<Ipv4Addr>,
    pub port: u16,
    pub interface_ip: Ipv4Addr,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StreamSpec {
    /// Device number (receiver `DeckLink IP 100G (N)`).
    pub device: u32,
    pub receiver_id: String,
    /// Index = leg (0 red, 1 blue); `None` = leg not routed.
    pub legs: [Option<LegSpec>; LEGS],
    pub format: VideoFormat,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct StreamStatus {
    pub running: bool,
    pub error: Option<String>,
    pub frames_per_sec: f64,
    pub stats: AsmStats,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PortStatus {
    pub pci: String,
    pub ipackets: u64,
    /// Dropped by the NIC because the queue was full (we were too slow).
    pub imissed: u64,
    pub ierrors: u64,
    pub rx_nombuf: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RxStatus {
    pub ready: bool,
    pub error: Option<String>,
    pub ports: Vec<PortStatus>,
}

pub struct RxConfig {
    /// PCI address per leg, e.g. `0000:8b:00.0`.
    pub pci: Vec<String>,
    pub numa_node: u32,
    pub rx_cpu: u32,
    pub socket_mem_mb: u32,
    pub queues: u16,
    pub igmp_join: bool,
    pub eal_args: Vec<String>,
}

/// Handle to the receive thread.
#[derive(Clone)]
pub struct Rx {
    #[cfg_attr(not(feature = "dpdk"), allow(dead_code))]
    tx: std::sync::mpsc::Sender<Cmd>,
    pub status: Arc<Mutex<RxStatus>>,
}

#[cfg_attr(not(feature = "dpdk"), allow(dead_code))]
enum Cmd {
    Start {
        spec: StreamSpec,
        sink: Box<dyn FrameSink>,
        status: Arc<Mutex<StreamStatus>>,
        reply: std::sync::mpsc::Sender<Result<(), String>>,
    },
    Stop {
        device: u32,
        reply: std::sync::mpsc::Sender<()>,
    },
}

impl Rx {
    /// Start a stream; blocks until its flow rules are in place.
    pub fn start_stream(
        &self,
        spec: StreamSpec,
        sink: Box<dyn FrameSink>,
        status: Arc<Mutex<StreamStatus>>,
    ) -> Result<(), String> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .send(Cmd::Start { spec, sink, status, reply })
            .map_err(|_| "receive thread is gone".to_string())?;
        rx.recv().map_err(|_| "receive thread is gone".to_string())?
    }

    pub fn stop_stream(&self, device: u32) {
        let (reply, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::Stop { device, reply }).is_ok() {
            let _ = rx.recv();
        }
    }
}

/// Fraction of a second between status publications.
#[cfg_attr(not(feature = "dpdk"), allow(dead_code))]
const PUBLISH_EVERY: std::time::Duration = std::time::Duration::from_millis(500);

#[cfg_attr(not(feature = "dpdk"), allow(dead_code))]
fn publish(
    device: u32,
    fmt: &VideoFormat,
    status: &Mutex<StreamStatus>,
    stats: &AsmStats,
    last: &mut (Instant, u64),
) {
    let now = Instant::now();
    let dt = now.duration_since(last.0).as_secs_f64();
    let receiving = stats.frames > last.1;
    {
        let mut s = status.lock();
        if dt > 0.0 {
            s.frames_per_sec = (stats.frames - last.1) as f64 / dt;
        }
        s.stats = stats.clone();
    }
    *last = (now, stats.frames);
    publish_input(device, fmt, receiving);
}

/// Report format + liveness to the capture side (channel `device: ST 2110 (N)`).
pub(crate) fn publish_input(device: u32, fmt: &VideoFormat, receiving: bool) {
    let mode = roc_pipelines::mode_from_geometry(
        fmt.width as i32,
        fmt.height as i32,
        fmt.rate_num as i32,
        fmt.rate_den as i32,
        fmt.interlaced,
    );
    roc_pipelines::publish_st2110_input(
        device,
        Some(roc_pipelines::St2110Input {
            mode,
            gst_format: fmt.gst_format(),
            width: fmt.width,
            height: fmt.height,
            rate_num: fmt.rate_num,
            rate_den: fmt.rate_den,
            receiving,
            updated: Instant::now(),
        }),
    );
}

#[cfg(not(feature = "dpdk"))]
pub fn start(_cfg: RxConfig) -> Result<Rx, String> {
    Err("built without the dpdk feature".into())
}

#[cfg(feature = "dpdk")]
pub use dpdk::start;

#[cfg(feature = "dpdk")]
mod dpdk {
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::net::UdpSocket;
    use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
    use std::time::Duration;

    use super::*;
    use crate::assembler::Assembler;
    use crate::rtp::udp_payload;

    type Mbuf = *mut c_void;

    extern "C" {
        fn roc_dpdk_eal_init(argc: c_int, argv: *mut *mut c_char) -> c_int;
        fn roc_dpdk_port_by_pci(pci: *const c_char, port: *mut u16) -> c_int;
        fn roc_dpdk_port_start(port: u16, nb_rxq: u16, nb_desc: u16, nb_mbufs: u32, err: *mut c_char, errlen: usize) -> c_int;
        fn roc_dpdk_flow_add(port: u16, queue: u16, dst_be: u32, src_be: u32, dport: u16, err: *mut c_char, errlen: usize) -> *mut c_void;
        fn roc_dpdk_flow_del(port: u16, flow: *mut c_void, err: *mut c_char, errlen: usize) -> c_int;
        fn roc_dpdk_rx(port: u16, queue: u16, bufs: *mut Mbuf, n: u16) -> u16;
        fn roc_dpdk_pkt(m: *const c_void, len: *mut u32, nb_segs: *mut u32) -> *const u8;
        fn roc_dpdk_free_bulk(bufs: *mut Mbuf, n: u32);
        fn roc_dpdk_port_stats(port: u16, ipackets: *mut u64, imissed: *mut u64, ierrors: *mut u64, rx_nombuf: *mut u64) -> c_int;
    }

    const BURST: usize = 64;
    const NB_DESC: u16 = 4096;

    struct ErrBuf([c_char; 512]);

    impl ErrBuf {
        fn new() -> Self {
            ErrBuf([0; 512])
        }
        fn ptr(&mut self) -> *mut c_char {
            self.0.as_mut_ptr()
        }
        fn text(&self) -> String {
            unsafe { CStr::from_ptr(self.0.as_ptr()) }.to_string_lossy().into_owned()
        }
    }

    struct Leg {
        index: usize,
        port: u16,
        flow: *mut c_void,
        /// Kernel-side group membership (multicast MAC / IGMP), never read.
        _join: Option<UdpSocket>,
    }

    struct Active {
        device: u32,
        queue: u16,
        legs: Vec<Leg>,
        asm: Assembler,
        sink: Box<dyn FrameSink>,
        status: Arc<Mutex<StreamStatus>>,
        last: (Instant, u64),
    }

    pub fn start(cfg: RxConfig) -> Result<Rx, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let status = Arc::new(Mutex::new(RxStatus::default()));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let st = status.clone();
        std::thread::Builder::new()
            .name("st2110-rx".into())
            .spawn(move || run(cfg, rx, st, ready_tx))
            .map_err(|e| format!("spawn receive thread: {e}"))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Rx { tx, status }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("receive thread exited during init".into()),
        }
    }

    fn eal_args(cfg: &RxConfig) -> Vec<String> {
        let mut mem = vec!["0".to_string(); cfg.numa_node as usize + 1];
        mem[cfg.numa_node as usize] = cfg.socket_mem_mb.to_string();
        let mut a = vec![
            "roc-media-engine".to_string(),
            "-l".into(),
            cfg.rx_cpu.to_string(),
            "--in-memory".into(),
            "--socket-mem".into(),
            mem.join(","),
            "--no-telemetry".into(),
        ];
        for pci in &cfg.pci {
            a.push("-a".into());
            a.push(pci.clone());
        }
        a.extend(cfg.eal_args.iter().cloned());
        a
    }

    fn init(cfg: &RxConfig) -> Result<Vec<u16>, String> {
        let args = eal_args(cfg);
        tracing::info!(args = %args.join(" "), "ST 2110: initialising DPDK EAL");
        // EAL keeps (and may reorder) argv for the life of the process.
        let mut argv: Vec<*mut c_char> = args
            .iter()
            .map(|s| CString::new(s.as_str()).expect("EAL arg with NUL").into_raw())
            .collect();
        let rc = unsafe { roc_dpdk_eal_init(argv.len() as c_int, argv.as_mut_ptr()) };
        std::mem::forget(argv);
        if rc < 0 {
            return Err(format!("rte_eal_init failed ({rc}); see DPDK messages in the log"));
        }
        let mut ports = Vec::new();
        for pci in &cfg.pci {
            let c = CString::new(pci.as_str()).map_err(|e| e.to_string())?;
            let mut port = 0u16;
            if unsafe { roc_dpdk_port_by_pci(c.as_ptr(), &mut port) } != 0 {
                return Err(format!("no DPDK port for {pci} (mlx5 PMD loaded?)"));
            }
            let mut err = ErrBuf::new();
            let nb_mbufs = ((cfg.queues as u32 * NB_DESC as u32) * 2).next_power_of_two() - 1;
            let rc = unsafe { roc_dpdk_port_start(port, cfg.queues, NB_DESC, nb_mbufs, err.ptr(), 512) };
            if rc != 0 {
                return Err(format!("port {pci}: {}", err.text()));
            }
            tracing::info!(%pci, port, queues = cfg.queues, "ST 2110: DPDK port started (flow isolation)");
            ports.push(port);
        }
        Ok(ports)
    }

    fn run(
        cfg: RxConfig,
        cmds: Receiver<Cmd>,
        status: Arc<Mutex<RxStatus>>,
        ready: std::sync::mpsc::Sender<Result<(), String>>,
    ) {
        let ports = match init(&cfg) {
            Ok(p) => p,
            Err(e) => {
                status.lock().error = Some(e.clone());
                let _ = ready.send(Err(e));
                return;
            }
        };
        {
            let mut s = status.lock();
            s.ready = true;
            s.ports = cfg.pci.iter().map(|p| PortStatus { pci: p.clone(), ..Default::default() }).collect();
        }
        let _ = ready.send(Ok(()));

        let mut free_queues: Vec<u16> = (0..cfg.queues).rev().collect();
        let mut streams: Vec<Active> = Vec::new();
        let mut bufs: [Mbuf; BURST] = [std::ptr::null_mut(); BURST];
        let mut last_port_stats = Instant::now();

        loop {
            // Commands: block while idle, poll while streaming.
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
                Some(Cmd::Start { spec, sink, status, reply }) => {
                    let r = start_stream(&ports, cfg.igmp_join, &mut free_queues, &mut streams, spec, sink, status);
                    let _ = reply.send(r);
                }
                Some(Cmd::Stop { device, reply }) => {
                    if let Some(i) = streams.iter().position(|s| s.device == device) {
                        let s = streams.swap_remove(i);
                        stop_stream(s, &mut free_queues, &mut bufs);
                    }
                    let _ = reply.send(());
                }
                None => {}
            }

            for s in streams.iter_mut() {
                for li in 0..s.legs.len() {
                    let (port, leg) = (s.legs[li].port, s.legs[li].index);
                    let n = unsafe { roc_dpdk_rx(port, s.queue, bufs.as_mut_ptr(), BURST as u16) } as usize;
                    if n == 0 {
                        continue;
                    }
                    let sink = &mut s.sink;
                    for &m in &bufs[..n] {
                        let (mut len, mut segs) = (0u32, 0u32);
                        let p = unsafe { roc_dpdk_pkt(m, &mut len, &mut segs) };
                        let frame = unsafe { std::slice::from_raw_parts(p, len as usize) };
                        match udp_payload(frame) {
                            Some(rtp) if segs == 1 => s.asm.push(leg, rtp, &mut |f| sink.frame(f)),
                            _ => s.asm.stats.packets_bad += 1,
                        }
                    }
                    unsafe { roc_dpdk_free_bulk(bufs.as_mut_ptr(), n as u32) };
                }
                if s.last.0.elapsed() >= PUBLISH_EVERY {
                    publish(s.device, s.asm.format(), &s.status, &s.asm.stats, &mut s.last);
                }
            }

            if last_port_stats.elapsed() >= Duration::from_secs(1) {
                last_port_stats = Instant::now();
                let mut st = status.lock();
                for (i, &port) in ports.iter().enumerate() {
                    let p = &mut st.ports[i];
                    unsafe {
                        roc_dpdk_port_stats(port, &mut p.ipackets, &mut p.imissed, &mut p.ierrors, &mut p.rx_nombuf);
                    }
                }
            }
        }
        tracing::warn!("ST 2110 receive thread stopped");
    }

    fn start_stream(
        ports: &[u16],
        igmp_join: bool,
        free_queues: &mut Vec<u16>,
        streams: &mut Vec<Active>,
        spec: StreamSpec,
        sink: Box<dyn FrameSink>,
        status: Arc<Mutex<StreamStatus>>,
    ) -> Result<(), String> {
        if streams.iter().any(|s| s.device == spec.device) {
            return Err(format!("device {} already receiving", spec.device));
        }
        let queue = free_queues.pop().ok_or("no free RX queue (raise st2110.queues)")?;
        let mut legs: Vec<Leg> = Vec::new();
        for (index, l) in spec.legs.iter().enumerate() {
            let Some(l) = l else { continue };
            let Some(&port) = ports.get(index) else {
                tracing::warn!(device = spec.device, leg = index, "ST 2110: no port for leg; ignored");
                continue;
            };
            let mut err = ErrBuf::new();
            let src = l.source.map(|s| u32::from(s).to_be()).unwrap_or(0);
            let flow = unsafe {
                roc_dpdk_flow_add(port, queue, u32::from(l.group).to_be(), src, l.port, err.ptr(), 512)
            };
            if flow.is_null() {
                let e = format!("leg {index} flow rule: {}", err.text());
                for leg in legs {
                    destroy_flow(&leg);
                }
                free_queues.push(queue);
                return Err(e);
            }
            legs.push(Leg { index, port, flow, _join: if igmp_join { kernel_join(l) } else { None } });
        }
        if legs.is_empty() {
            free_queues.push(queue);
            return Err("no routed legs".into());
        }
        tracing::info!(
            device = spec.device,
            queue,
            legs = legs.len(),
            format = %spec.format.describe(),
            "ST 2110: video receive started"
        );
        {
            let mut s = status.lock();
            s.running = true;
            s.error = None;
        }
        publish_input(spec.device, &spec.format, false);
        streams.push(Active {
            device: spec.device,
            queue,
            legs,
            asm: Assembler::new(spec.format),
            sink,
            status,
            last: (Instant::now(), 0),
        });
        Ok(())
    }

    fn destroy_flow(leg: &Leg) {
        let mut err = ErrBuf::new();
        if unsafe { roc_dpdk_flow_del(leg.port, leg.flow, err.ptr(), 512) } != 0 {
            tracing::warn!(port = leg.port, error = %err.text(), "ST 2110: flow destroy failed");
        }
    }

    fn stop_stream(s: Active, free_queues: &mut Vec<u16>, bufs: &mut [Mbuf; BURST]) {
        for leg in &s.legs {
            destroy_flow(leg);
        }
        // Drain what is still queued so the next user of this queue starts clean.
        for leg in &s.legs {
            for _ in 0..1024 {
                let n = unsafe { roc_dpdk_rx(leg.port, s.queue, bufs.as_mut_ptr(), BURST as u16) };
                if n == 0 {
                    break;
                }
                unsafe { roc_dpdk_free_bulk(bufs.as_mut_ptr(), n as u32) };
            }
        }
        {
            let mut st = s.status.lock();
            st.running = false;
            st.frames_per_sec = 0.0;
            st.stats = s.asm.stats.clone();
        }
        roc_pipelines::publish_st2110_input(s.device, None);
        tracing::info!(device = s.device, frames = s.asm.stats.frames, "ST 2110: video receive stopped");
        free_queues.push(s.queue);
    }

    /// Join the group on the kernel netdev as well. The socket is bound to an
    /// ephemeral port, so anything that still reaches the kernel is dropped
    /// there instead of being buffered.
    fn kernel_join(l: &LegSpec) -> Option<UdpSocket> {
        use std::os::fd::AsRawFd;
        let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
        let rc = match l.source {
            Some(src) => {
                #[repr(C)]
                struct IpMreqSource {
                    multiaddr: u32,
                    interface: u32,
                    sourceaddr: u32,
                }
                let m = IpMreqSource {
                    multiaddr: u32::from(l.group).to_be(),
                    interface: u32::from(l.interface_ip).to_be(),
                    sourceaddr: u32::from(src).to_be(),
                };
                unsafe {
                    libc::setsockopt(
                        sock.as_raw_fd(),
                        libc::IPPROTO_IP,
                        libc::IP_ADD_SOURCE_MEMBERSHIP,
                        &m as *const _ as *const c_void,
                        std::mem::size_of::<IpMreqSource>() as libc::socklen_t,
                    )
                }
            }
            None => match sock.join_multicast_v4(&l.group, &l.interface_ip) {
                Ok(()) => 0,
                Err(_) => -1,
            },
        };
        if rc != 0 {
            tracing::warn!(group = %l.group, iface = %l.interface_ip, error = %std::io::Error::last_os_error(), "ST 2110: kernel group join failed (DPDK flow still installed)");
            return None;
        }
        Some(sock)
    }
}
