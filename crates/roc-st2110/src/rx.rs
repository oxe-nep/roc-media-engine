//! Receive thread. With the `dpdk` feature it owns EAL and both ports: one
//! queue per stream on each port, one flow rule per leg steering that leg's
//! group/source/port into the queue, and a busy-poll loop feeding each
//! stream's depacketizer. Without the feature, starting it returns an error.

use std::sync::Arc;

use parking_lot::Mutex;
use serde::Serialize;

use crate::stream::{Depacketizer, StreamKey, StreamSpec, StreamStatus};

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

/// Handle to the receive path (its control thread).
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
        depay: Box<dyn Depacketizer>,
        status: Arc<Mutex<StreamStatus>>,
        reply: std::sync::mpsc::Sender<Result<(), String>>,
    },
    Stop {
        key: StreamKey,
        reply: std::sync::mpsc::Sender<()>,
    },
}

impl Rx {
    /// Start a stream; blocks until its flow rules are in place.
    pub fn start_stream(
        &self,
        spec: StreamSpec,
        depay: Box<dyn Depacketizer>,
        status: Arc<Mutex<StreamStatus>>,
    ) -> Result<(), String> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .send(Cmd::Start { spec, depay, status, reply })
            .map_err(|_| "receive thread is gone".to_string())?;
        rx.recv().map_err(|_| "receive thread is gone".to_string())?
    }

    pub fn stop_stream(&self, key: StreamKey) {
        let (reply, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::Stop { key, reply }).is_ok() {
            let _ = rx.recv();
        }
    }
}

/// Interval between status publications.
#[cfg_attr(not(feature = "dpdk"), allow(dead_code))]
const PUBLISH_EVERY: std::time::Duration = std::time::Duration::from_millis(500);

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
    use std::time::{Duration, Instant};

    use super::*;
    use crate::rtp::udp_payload;
    use crate::stream::LegSpec;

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
        fn roc_dpdk_thread_register() -> c_int;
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

    // The flow handle is only used by the control thread (create/destroy);
    // the receive thread just carries it while the stream is polled.
    unsafe impl Send for Leg {}

    struct Active {
        key: StreamKey,
        queue: u16,
        legs: Vec<Leg>,
        depay: Box<dyn Depacketizer>,
        last_publish: Instant,
    }

    /// Control thread → receive thread. Everything that can block (flow rules,
    /// IGMP joins) happens on the control thread, so starting or stopping one
    /// stream never stalls the polling of the others (a 4096-entry ring holds
    /// ~19 ms of 1080p50 video).
    enum RxCmd {
        Add(Active),
        Remove { key: StreamKey, reply: std::sync::mpsc::Sender<Option<Active>> },
    }

    pub fn start(cfg: RxConfig) -> Result<Rx, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let status = Arc::new(Mutex::new(RxStatus::default()));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let st = status.clone();
        std::thread::Builder::new()
            .name("st2110-ctl".into())
            .spawn(move || control(cfg, rx, st, ready_tx))
            .map_err(|e| format!("spawn control thread: {e}"))?;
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

    /// Control thread: starts the receive thread (which initialises EAL and
    /// is pinned to `rx_cpu` by it), then handles stream start/stop. It keeps
    /// the process's normal CPU affinity, registered with EAL as a non-EAL
    /// thread so it may call the (thread-safe, mlx5) flow API and free mbufs.
    fn control(
        cfg: RxConfig,
        cmds: Receiver<Cmd>,
        status: Arc<Mutex<RxStatus>>,
        ready: std::sync::mpsc::Sender<Result<(), String>>,
    ) {
        let igmp_join = cfg.igmp_join;
        let queues = cfg.queues;
        let (rx_tx, rx_cmds) = std::sync::mpsc::channel::<RxCmd>();
        let (init_tx, init_rx) = std::sync::mpsc::channel();
        let st = status.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("st2110-rx".into())
            .spawn(move || run(cfg, rx_cmds, st, init_tx))
        {
            let _ = ready.send(Err(format!("spawn receive thread: {e}")));
            return;
        }
        let ports = match init_rx.recv() {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => {
                status.lock().error = Some(e.clone());
                let _ = ready.send(Err(e));
                return;
            }
            Err(_) => {
                let _ = ready.send(Err("receive thread exited during init".into()));
                return;
            }
        };
        if unsafe { roc_dpdk_thread_register() } != 0 {
            tracing::warn!("ST 2110: rte_thread_register failed for the control thread");
        }
        let _ = ready.send(Ok(()));

        let mut free_queues: Vec<u16> = (0..queues).rev().collect();
        let mut active: Vec<StreamKey> = Vec::new();
        while let Ok(cmd) = cmds.recv() {
            match cmd {
                Cmd::Start { spec, depay, status, reply } => {
                    let key = spec.key();
                    let r = if active.contains(&key) {
                        Err(format!("device {} {:?} already receiving", key.0, key.1))
                    } else {
                        prepare_stream(&ports, igmp_join, &mut free_queues, spec, depay).and_then(|a| {
                            rx_tx.send(RxCmd::Add(a)).map_err(|_| "receive thread is gone".to_string())
                        })
                    };
                    if r.is_ok() {
                        active.push(key);
                        let mut s = status.lock();
                        s.running = true;
                        s.error = None;
                    }
                    let _ = reply.send(r);
                }
                Cmd::Stop { key, reply } => {
                    if let Some(i) = active.iter().position(|k| *k == key) {
                        active.swap_remove(i);
                        let (tx, rx) = std::sync::mpsc::channel();
                        if rx_tx.send(RxCmd::Remove { key, reply: tx }).is_ok() {
                            if let Ok(Some(s)) = rx.recv() {
                                stop_stream(s, &mut free_queues);
                            }
                        }
                    }
                    let _ = reply.send(());
                }
            }
        }
    }

    fn run(
        cfg: RxConfig,
        cmds: Receiver<RxCmd>,
        status: Arc<Mutex<RxStatus>>,
        ready: std::sync::mpsc::Sender<Result<Vec<u16>, String>>,
    ) {
        let ports = match init(&cfg) {
            Ok(p) => p,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        {
            let mut s = status.lock();
            s.ready = true;
            s.ports = cfg.pci.iter().map(|p| PortStatus { pci: p.clone(), ..Default::default() }).collect();
        }
        let _ = ready.send(Ok(ports.clone()));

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
                Some(RxCmd::Add(a)) => streams.push(a),
                Some(RxCmd::Remove { key, reply }) => {
                    let s = streams.iter().position(|s| s.key == key).map(|i| streams.swap_remove(i));
                    let _ = reply.send(s);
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
                    for &m in &bufs[..n] {
                        let (mut len, mut segs) = (0u32, 0u32);
                        let p = unsafe { roc_dpdk_pkt(m, &mut len, &mut segs) };
                        let frame = unsafe { std::slice::from_raw_parts(p, len as usize) };
                        match udp_payload(frame) {
                            Some(rtp) if segs == 1 => s.depay.push(leg, rtp),
                            _ => s.depay.bad_packet(),
                        }
                    }
                    unsafe { roc_dpdk_free_bulk(bufs.as_mut_ptr(), n as u32) };
                }
                if s.last_publish.elapsed() >= PUBLISH_EVERY {
                    s.last_publish = Instant::now();
                    s.depay.publish();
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

    /// Queue + flow rules (+ kernel joins) for a stream, on the control thread.
    fn prepare_stream(
        ports: &[u16],
        igmp_join: bool,
        free_queues: &mut Vec<u16>,
        spec: StreamSpec,
        depay: Box<dyn Depacketizer>,
    ) -> Result<Active, String> {
        let key = spec.key();
        let queue = free_queues.pop().ok_or("no free RX queue (raise st2110.queues)")?;
        let t0 = Instant::now();
        let mut legs: Vec<Leg> = Vec::new();
        for (index, l) in spec.legs.iter().enumerate() {
            let Some(l) = l else { continue };
            let Some(&port) = ports.get(index) else {
                tracing::warn!(device = key.0, leg = index, "ST 2110: no port for leg; ignored");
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
            device = key.0,
            queue,
            legs = legs.len(),
            kind = ?key.1,
            format = %spec.describe(),
            setup_ms = t0.elapsed().as_millis() as u64,
            "ST 2110: receive started"
        );
        Ok(Active { key, queue, legs, depay, last_publish: Instant::now() })
    }

    fn destroy_flow(leg: &Leg) {
        let mut err = ErrBuf::new();
        if unsafe { roc_dpdk_flow_del(leg.port, leg.flow, err.ptr(), 512) } != 0 {
            tracing::warn!(port = leg.port, error = %err.text(), "ST 2110: flow destroy failed");
        }
    }

    /// On the control thread, after the receive thread let go of the stream.
    fn stop_stream(mut s: Active, free_queues: &mut Vec<u16>) {
        for leg in &s.legs {
            destroy_flow(leg);
        }
        // Drain what is still queued so the next user of this queue starts clean.
        let mut bufs: [Mbuf; BURST] = [std::ptr::null_mut(); BURST];
        for leg in &s.legs {
            for _ in 0..1024 {
                let n = unsafe { roc_dpdk_rx(leg.port, s.queue, bufs.as_mut_ptr(), BURST as u16) };
                if n == 0 {
                    break;
                }
                unsafe { roc_dpdk_free_bulk(bufs.as_mut_ptr(), n as u32) };
            }
        }
        s.depay.stopped();
        tracing::info!(device = s.key.0, kind = ?s.key.1, "ST 2110: receive stopped");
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
