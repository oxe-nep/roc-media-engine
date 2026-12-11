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
    pub ibytes: u64,
    /// Both directions of the port (senders share it).
    pub opackets: u64,
    pub obytes: u64,
    pub oerrors: u64,
    pub link_up: bool,
    /// 0 = unknown.
    pub speed_mbps: u32,
    pub mac: String,
}

/// One busy-polling receive thread.
#[derive(Clone, Debug, Default, Serialize)]
pub struct WorkerStatus {
    pub cpu: u32,
    pub streams: usize,
    /// Share of the last second spent handling packets (the rest is empty
    /// polls), percent. Near 100 = this core is saturated.
    pub busy_pct: f64,
}

/// Transmit counters of one port, incl. the mlx5 send-scheduler's (`tx_pp_*`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct TxPortStatus {
    pub pci: String,
    pub opackets: u64,
    pub oerrors: u64,
    pub scheduler: std::collections::BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RxStatus {
    pub ready: bool,
    pub error: Option<String>,
    pub ports: Vec<PortStatus>,
    pub workers: Vec<WorkerStatus>,
    /// Transmit side (present when senders are configured).
    pub tx: Option<TxStatus>,
}

/// One transmit thread.
#[derive(Clone, Debug, Default, Serialize)]
pub struct TxThreadStatus {
    pub cpu: u32,
    pub streams: usize,
    /// Share of the last second spent in passes that built or sent packets.
    pub busy_pct: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TxStatus {
    pub cpus: Vec<u32>,
    pub threads: Vec<TxThreadStatus>,
    /// `timestamps` or `rate` (see st2110.tx_pacing).
    pub pacing: String,
    /// The NIC paces packets (mlx5 tx_pp).
    pub hardware_pacing: bool,
    pub streams: usize,
    pub ports: Vec<TxPortStatus>,
    pub error: Option<String>,
}

pub struct RxConfig {
    /// PCI address per leg, e.g. `0000:8b:00.0`.
    pub pci: Vec<String>,
    pub numa_node: u32,
    /// Receive cores; the first is the EAL main lcore. Never empty.
    pub rx_cpus: Vec<u32>,
    pub socket_mem_mb: u32,
    pub queues: u16,
    pub igmp_join: bool,
    pub eal_args: Vec<String>,
    /// Transmit cores, one thread each; empty = no transmit path.
    pub tx_cpus: Vec<u32>,
    /// TX queues per port for sender streams (one per stream).
    pub tx_queues: u16,
    /// mlx5 send-scheduling granularity, ns; 0 = software timing.
    pub tx_pp_ns: u32,
    /// Minimum gap between timed packets of a stream, ns (0 = all timed).
    pub tx_ts_gap_ns: u32,
    /// Video queues get a hardware rate limit; only frame starts are timed.
    pub tx_rate_pacing: bool,
    /// Added to the computed rate (0.01 = 1 %).
    pub tx_rate_margin: f64,
    /// Extra mlx5 devargs, appended to each port's.
    pub tx_devargs: Option<String>,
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
    StartTx {
        start: crate::tx::TxStart,
        reply: std::sync::mpsc::Sender<Result<(), String>>,
    },
    StopTx {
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

    /// Start a sender stream on the transmit thread.
    pub fn start_sender(&self, start: crate::tx::TxStart) -> Result<(), String> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .send(Cmd::StartTx { start, reply })
            .map_err(|_| "receive thread is gone".to_string())?;
        rx.recv().map_err(|_| "receive thread is gone".to_string())?
    }

    pub fn stop_sender(&self, key: StreamKey) {
        let (reply, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::StopTx { key, reply }).is_ok() {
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
        fn roc_dpdk_port_start(
            port: u16,
            nb_rxq: u16,
            nb_desc: u16,
            nb_mbufs: u32,
            nb_txq: u16,
            tx_desc: u16,
            tx_sched: c_int,
            err: *mut c_char,
            errlen: usize,
        ) -> c_int;
        fn roc_dpdk_tx_pool(n: u32, port: u16, err: *mut c_char, errlen: usize) -> *mut c_void;
        fn roc_dpdk_pool_ops(mp: *mut c_void) -> *const c_char;
        fn roc_dpdk_set_rate(port: u16, queue: u16, mbps: u32) -> c_int;
        fn roc_dpdk_mac(port: u16, mac: *mut u8) -> c_int;
        fn roc_dpdk_tx_stats(port: u16, opackets: *mut u64, oerrors: *mut u64) -> c_int;
        fn roc_dpdk_xstat(port: u16, name: *const c_char, value: *mut u64) -> c_int;
        fn roc_dpdk_flow_add(port: u16, queue: u16, dst_be: u32, src_be: u32, dport: u16, err: *mut c_char, errlen: usize) -> *mut c_void;
        fn roc_dpdk_flow_del(port: u16, flow: *mut c_void, err: *mut c_char, errlen: usize) -> c_int;
        fn roc_dpdk_rx(port: u16, queue: u16, bufs: *mut Mbuf, n: u16) -> u16;
        fn roc_dpdk_pkt(m: *const c_void, len: *mut u32, nb_segs: *mut u32) -> *const u8;
        fn roc_dpdk_free_bulk(bufs: *mut Mbuf, n: u32);
        fn roc_dpdk_port_stats(port: u16, ipackets: *mut u64, imissed: *mut u64, ierrors: *mut u64, rx_nombuf: *mut u64) -> c_int;
        fn roc_dpdk_port_info(
            port: u16,
            ibytes: *mut u64,
            obytes: *mut u64,
            opackets: *mut u64,
            oerrors: *mut u64,
            link_up: *mut c_int,
            speed_mbps: *mut u32,
        ) -> c_int;
        fn roc_dpdk_thread_register() -> c_int;
        fn sched_setaffinity(pid: c_int, size: usize, mask: *const u8) -> c_int;
    }

    const BURST: usize = 64;
    const NB_DESC: u16 = 4096;
    const TX_DESC: u16 = 2048;
    /// mlx5 send-scheduler counters worth watching.
    const TX_PP_XSTATS: &[&str] = &[
        "tx_pp_missed_interrupt_errors",
        "tx_pp_rearm_queue_errors",
        "tx_pp_clock_queue_errors",
        "tx_pp_timestamp_past_errors",
        "tx_pp_timestamp_future_errors",
        "tx_pp_jitter",
        "tx_pp_wander",
        "tx_pp_sync_lost",
    ];

    fn tx_enabled(cfg: &RxConfig) -> bool {
        !cfg.tx_cpus.is_empty() && cfg.tx_queues > 0
    }

    /// Send scheduling (tx_pp). Not with rate pacing: on ConnectX-6 Dx a queue
    /// rate limit cannot be combined with wait-on-time scheduling (DPDK mlx5
    /// guide, "Tx Rate Limiting"), so rate pacing runs without the clock queue.
    fn tx_hw(cfg: &RxConfig) -> bool {
        tx_enabled(cfg) && cfg.tx_pp_ns > 0 && !cfg.tx_rate_pacing
    }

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

    /// What the receive thread polls for one leg.
    #[derive(Clone, Copy)]
    struct Leg {
        index: usize,
        port: u16,
    }

    /// A leg's steering, owned by the control thread.
    struct Flow {
        port: u16,
        flow: *mut c_void,
        /// Kernel-side group membership (multicast MAC / IGMP), never read.
        _join: Option<UdpSocket>,
    }

    struct Active {
        key: StreamKey,
        queue: u16,
        legs: Vec<Leg>,
        depay: Box<dyn Depacketizer>,
        last_publish: Instant,
    }

    /// Control-thread record of a running stream.
    struct Running {
        key: StreamKey,
        queue: u16,
        worker: usize,
        legs: Vec<Leg>,
        flows: Vec<Flow>,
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
            cfg.rx_cpus[0].to_string(),
            "--in-memory".into(),
            "--socket-mem".into(),
            mem.join(","),
            "--no-telemetry".into(),
        ];
        for pci in &cfg.pci {
            a.push("-a".into());
            // Send scheduling is a probe-time devarg.
            let mut d = if tx_hw(cfg) { format!("{pci},tx_pp={}", cfg.tx_pp_ns) } else { pci.clone() };
            if let Some(extra) = cfg.tx_devargs.as_deref().filter(|_| tx_enabled(cfg)) {
                d = format!("{d},{}", extra.trim().trim_start_matches(','));
            }
            a.push(d);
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
            // Every descriptor holds an mbuf, plus as many again in flight. Not
            // rounded up to a power of two: with many queues that doubles the
            // hugepage need (68 queues: 557k vs 1M mbufs, ~1.3 vs 2.4 GB/port).
            let nb_mbufs = cfg.queues as u32 * NB_DESC as u32 * 2 - 1;
            let txq = if tx_enabled(cfg) { 1 + cfg.tx_queues } else { 1 };
            let rc = unsafe {
                roc_dpdk_port_start(port, cfg.queues, NB_DESC, nb_mbufs, txq, TX_DESC, tx_hw(cfg) as c_int, err.ptr(), 512)
            };
            if rc != 0 {
                return Err(format!("port {pci}: {}", err.text()));
            }
            tracing::info!(%pci, port, queues = cfg.queues, "ST 2110: DPDK port started (flow isolation)");
            ports.push(port);
        }
        Ok(ports)
    }

    /// Relative receive cost of a stream, for spreading them over workers.
    fn weight(key: &StreamKey) -> u32 {
        match key.1 {
            crate::stream::Kind::Video => 20,
            crate::stream::Kind::Audio => 1,
        }
    }

    /// Pin the calling thread to `cpu`.
    fn pin_to(cpu: u32) -> bool {
        let mut mask = [0u8; 128];
        let (byte, bit) = (cpu as usize / 8, cpu % 8);
        if byte >= mask.len() {
            return false;
        }
        mask[byte] |= 1 << bit;
        unsafe { sched_setaffinity(0, mask.len(), mask.as_ptr()) == 0 }
    }

    /// Control thread: starts receive worker 0 (which initialises EAL and is
    /// pinned to the first rx CPU by it), then the other workers (pinned and
    /// registered with EAL), then handles stream start/stop. It keeps the
    /// process's normal CPU affinity, registered with EAL as a non-EAL
    /// thread so it may call the (thread-safe, mlx5) flow API and free mbufs.
    fn control(
        cfg: RxConfig,
        cmds: Receiver<Cmd>,
        status: Arc<Mutex<RxStatus>>,
        ready: std::sync::mpsc::Sender<Result<(), String>>,
    ) {
        let igmp_join = cfg.igmp_join;
        let queues = cfg.queues;
        let cpus = cfg.rx_cpus.clone();
        let (tx_cpus, tx_queues, hw) =
            (if tx_enabled(&cfg) { cfg.tx_cpus.clone() } else { Vec::new() }, cfg.tx_queues, tx_hw(&cfg));
        let ts_gap = cfg.tx_ts_gap_ns as u64;
        // Rate pacing: queue rate limits, frame starts timed in software
        // against the NIC (PTP) clock; no tx_pp.
        let rate = cfg.tx_rate_pacing.then_some(cfg.tx_rate_margin);
        let pcis = cfg.pci.clone();
        status.lock().workers = cpus.iter().map(|&cpu| WorkerStatus { cpu, ..Default::default() }).collect();

        let (tx0, rx0) = std::sync::mpsc::channel::<RxCmd>();
        let (init_tx, init_rx) = std::sync::mpsc::channel();
        let st = status.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("st2110-rx0".into())
            .spawn(move || run(0, Some(cfg), Vec::new(), rx0, st, init_tx))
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
        let mut workers: Vec<std::sync::mpsc::Sender<RxCmd>> = vec![tx0];
        for (i, &cpu) in cpus.iter().enumerate().skip(1) {
            let (tx, rx) = std::sync::mpsc::channel::<RxCmd>();
            let (up_tx, up_rx) = std::sync::mpsc::channel();
            let st = status.clone();
            let p = ports.clone();
            let spawned = std::thread::Builder::new().name(format!("st2110-rx{i}")).spawn(move || {
                if !pin_to(cpu) {
                    let _ = up_tx.send(Err(format!("cannot pin receive worker to CPU {cpu}")));
                    return;
                }
                if unsafe { roc_dpdk_thread_register() } != 0 {
                    let _ = up_tx.send(Err(format!("rte_thread_register failed for CPU {cpu}")));
                    return;
                }
                run(i, None, p, rx, st, up_tx)
            });
            let r = match spawned {
                Ok(_) => up_rx.recv().unwrap_or(Err("receive worker exited".into())),
                Err(e) => Err(e.to_string()),
            };
            match r {
                Ok(_) => workers.push(tx),
                Err(e) => {
                    status.lock().error = Some(e.clone());
                    let _ = ready.send(Err(e));
                    return;
                }
            }
        }
        if unsafe { roc_dpdk_thread_register() } != 0 {
            tracing::warn!("ST 2110: rte_thread_register failed for the control thread");
        }
        tracing::info!(cpus = ?cpus, "ST 2110: receive workers running");

        let mut tx = match tx_cpus.is_empty() {
            false => match start_tx(&tx_cpus, tx_queues, hw, ts_gap, rate, &ports) {
                Ok(t) => {
                    status.lock().tx = Some(TxStatus {
                        cpus: tx_cpus.clone(),
                        threads: tx_cpus.iter().map(|&cpu| TxThreadStatus { cpu, ..Default::default() }).collect(),
                        pacing: if rate.is_some() { "rate" } else { "timestamps" }.into(),
                        hardware_pacing: hw,
                        ports: pcis.iter().map(|p| TxPortStatus { pci: p.clone(), ..Default::default() }).collect(),
                        ..Default::default()
                    });
                    Some(t)
                }
                Err(e) => {
                    // Receive keeps working without the transmit path.
                    tracing::error!(error = %e, "ST 2110: transmit path unavailable");
                    status.lock().tx = Some(TxStatus { cpus: tx_cpus.clone(), error: Some(e), ..Default::default() });
                    None
                }
            },
            true => None,
        };
        let _ = ready.send(Ok(()));

        let mut free_queues: Vec<u16> = (0..queues).rev().collect();
        let mut free_txq: Vec<u16> = (1..=tx_queues).rev().collect();
        let mut running: Vec<Running> = Vec::new();
        let mut sending: Vec<(StreamKey, u16)> = Vec::new();
        loop {
            let cmd = match cmds.recv_timeout(Duration::from_secs(1)) {
                Ok(c) => c,
                Err(RecvTimeoutError::Timeout) => {
                    read_rx_counters(&ports, &status);
                    if let Some(t) = tx.as_mut() {
                        read_tx_counters(&ports, &status);
                        let load = t.load();
                        if let Some(s) = status.lock().tx.as_mut() {
                            s.threads = load;
                        }
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };
            match cmd {
                Cmd::StartTx { start, reply } => {
                    let r = match &mut tx {
                        None => Err("no transmit path (set st2110.tx_cpus)".to_string()),
                        Some(_) if sending.iter().any(|(k, _)| *k == start.key) => {
                            Err(format!("device {} {:?} already sending", start.key.0, start.key.1))
                        }
                        Some(t) => match free_txq.pop() {
                            None => Err("no free TX queue".into()),
                            Some(q) => {
                                let key = start.key;
                                match t.add(q, start) {
                                    Ok(()) => {
                                        sending.push((key, q));
                                        Ok(())
                                    }
                                    Err(e) => {
                                        free_txq.push(q);
                                        Err(e)
                                    }
                                }
                            }
                        },
                    };
                    if let Some(s) = status.lock().tx.as_mut() {
                        s.streams = sending.len();
                    }
                    let _ = reply.send(r);
                }
                Cmd::StopTx { key, reply } => {
                    if let (Some(t), Some(i)) = (&mut tx, sending.iter().position(|(k, _)| *k == key)) {
                        let (_, q) = sending.swap_remove(i);
                        t.remove(key);
                        free_txq.push(q);
                        tracing::info!(device = key.0, kind = ?key.1, "ST 2110: sending stopped");
                    }
                    if let Some(s) = status.lock().tx.as_mut() {
                        s.streams = sending.len();
                    }
                    let _ = reply.send(());
                }
                Cmd::Start { spec, depay, status, reply } => {
                    let key = spec.key();
                    let r = if running.iter().any(|r| r.key == key) {
                        Err(format!("device {} {:?} already receiving", key.0, key.1))
                    } else {
                        // Least loaded worker.
                        let w = (0..workers.len())
                            .min_by_key(|&w| running.iter().filter(|r| r.worker == w).map(|r| weight(&r.key)).sum::<u32>())
                            .unwrap_or(0);
                        start_stream(&ports, igmp_join, &mut free_queues, w, &workers[w], spec, depay)
                    };
                    let r = r.map(|run| {
                        running.push(run);
                        let mut s = status.lock();
                        s.running = true;
                        s.error = None;
                    });
                    let _ = reply.send(r);
                }
                Cmd::Stop { key, reply } => {
                    if let Some(i) = running.iter().position(|r| r.key == key) {
                        let run = running.swap_remove(i);
                        let w = run.worker;
                        stop_stream(run, &workers[w], &mut free_queues);
                    }
                    let _ = reply.send(());
                }
            }
        }
    }

    /// One transmit thread, as the control thread sees it.
    struct TxThread {
        cpu: u32,
        cmds: std::sync::mpsc::Sender<crate::tx::dpdk::Cmd>,
        /// Time spent in busy passes, ns (written by the thread).
        busy_ns: Arc<std::sync::atomic::AtomicU64>,
        /// (busy_ns, when) at the last load reading.
        last: (u64, std::time::Instant),
        busy_pct: f64,
    }

    /// The transmit threads' handle, held by the control thread.
    struct TxHandle {
        threads: Vec<TxThread>,
        /// Stream → (thread, weight in packets/s, queue, rate-limited ports).
        placed: Vec<(StreamKey, usize, u64, u16, Vec<u16>)>,
        ports: Vec<u16>,
        macs: Vec<[u8; 6]>,
        /// `rate` pacing, with its margin.
        rate: Option<f64>,
    }

    impl TxHandle {
        /// The least loaded thread, by packets/s placed on it.
        fn pick(&self) -> usize {
            (0..self.threads.len())
                .min_by_key(|&t| self.placed.iter().filter(|p| p.1 == t).map(|p| p.2).sum::<u64>())
                .unwrap_or(0)
        }

        fn add(&mut self, queue: u16, s: crate::tx::TxStart) -> Result<(), String> {
            use crate::tx::dpdk::{Active, Cmd as TxCmd, Leg as TxLeg};
            let mut legs = Vec::new();
            for (i, l) in s.legs.iter().enumerate() {
                let Some((src, group, sport, dport)) = *l else { continue };
                let Some(&port) = self.ports.get(i) else { continue };
                legs.push(TxLeg::new(port, queue, crate::tx::leg_header(self.macs[i], src, group, sport, dport)));
            }
            if legs.is_empty() {
                return Err("no enabled leg".into());
            }
            let n = legs.len();
            let key = s.key;
            let weight = s.media.packet_rate();
            let t = self.pick();
            // Rate pacing: the queue's limit is set before the first packet.
            let mbps = self.rate.and_then(|m| s.media.rate_limit_mbps(m));
            let mut limited = Vec::new();
            if let Some(mbps) = mbps {
                for leg in &legs {
                    let rc = unsafe { roc_dpdk_set_rate(leg.port, queue, mbps) };
                    if rc != 0 {
                        for &p in &limited {
                            unsafe { roc_dpdk_set_rate(p, queue, 0) };
                        }
                        let why = if rc == -libc::ENOTSUP { " (not supported: DPDK 26.07+ needed)".to_string() } else { String::new() };
                        return Err(format!("rate limit {mbps} Mbps on port {} queue {queue}: error {rc}{why}", leg.port));
                    }
                    limited.push(leg.port);
                }
                s.status.lock().rate_limit_mbps = Some(mbps);
            }
            let mut active = Active::new(s.key, legs, s.media, s.status, s.source_dropped);
            active.rate_paced = mbps.is_some();
            if self.threads[t].cmds.send(TxCmd::Add(Box::new(active))).is_err() {
                for &p in &limited {
                    unsafe { roc_dpdk_set_rate(p, queue, 0) };
                }
                return Err("transmit thread is gone".to_string());
            }
            self.placed.push((key, t, weight, queue, limited));
            tracing::info!(device = key.0, kind = ?key.1, queue, legs = n, cpu = self.threads[t].cpu, rate_mbps = ?mbps, "ST 2110: sending started");
            Ok(())
        }

        fn remove(&mut self, key: StreamKey) {
            let Some(i) = self.placed.iter().position(|p| p.0 == key) else { return };
            let (_, t, _, queue, limited) = self.placed.swap_remove(i);
            let (reply, rx) = std::sync::mpsc::channel();
            if self.threads[t].cmds.send(crate::tx::dpdk::Cmd::Remove { key, reply }).is_ok() {
                // Dropped here, off the transmit thread.
                let _ = rx.recv();
            }
            // The queue may next carry a stream that must not be limited.
            for p in limited {
                let rc = unsafe { roc_dpdk_set_rate(p, queue, 0) };
                if rc != 0 {
                    tracing::warn!(port = p, queue, rc, "ST 2110: clearing a TX rate limit failed");
                }
            }
        }

        /// Per-thread load since the last call.
        fn load(&mut self) -> Vec<TxThreadStatus> {
            let now = std::time::Instant::now();
            let mut out = Vec::new();
            for (i, t) in self.threads.iter_mut().enumerate() {
                let busy = t.busy_ns.load(std::sync::atomic::Ordering::Relaxed);
                let since = now.duration_since(t.last.1).as_nanos() as f64;
                if since >= 5e8 {
                    t.busy_pct = ((busy - t.last.0) as f64 / since * 1000.0).round() / 10.0;
                    t.last = (busy, now);
                }
                let streams = self.placed.iter().filter(|p| p.1 == i).count();
                out.push(TxThreadStatus { cpu: t.cpu, streams, busy_pct: t.busy_pct });
            }
            out
        }
    }

    /// Create the TX mempool and start a transmit thread on each of `cpus`.
    fn start_tx(cpus: &[u32], tx_queues: u16, hw: bool, ts_gap: u64, rate: Option<f64>, ports: &[u16]) -> Result<TxHandle, String> {
        let mut err = ErrBuf::new();
        // One pool for all threads: each registered thread has its own cache.
        let n = (ports.len() as u32 * tx_queues as u32 * TX_DESC as u32 * 2).max(4096) - 1;
        let pool = unsafe { roc_dpdk_tx_pool(n, ports[0], err.ptr(), 512) };
        if pool.is_null() {
            return Err(format!("TX mempool ({n} mbufs): {}", err.text()));
        }
        // SAFETY: a live pool; the name is a static string in DPDK.
        let ops = unsafe { CStr::from_ptr(roc_dpdk_pool_ops(pool)) }.to_string_lossy().into_owned();
        let mut macs = Vec::new();
        for &p in ports {
            let mut mac = [0u8; 6];
            if unsafe { roc_dpdk_mac(p, mac.as_mut_ptr()) } != 0 {
                return Err(format!("port {p}: no MAC address"));
            }
            macs.push(mac);
        }
        let clock_port = ports[0];
        // Rate pacing (no tx_pp): NIC time from a clock thread, see `ClockOffset`.
        let clock = match rate.is_some() && !hw {
            true => {
                let off = crate::tx::dpdk::new_clock_offset();
                let o = off.clone();
                std::thread::Builder::new()
                    .name("st2110-clock".into())
                    .spawn(move || {
                        if unsafe { roc_dpdk_thread_register() } != 0 {
                            tracing::warn!("ST 2110: rte_thread_register failed for the clock thread");
                        }
                        crate::tx::dpdk::run_clock(clock_port, o)
                    })
                    .map_err(|e| format!("spawn clock thread: {e}"))?;
                let t0 = std::time::Instant::now();
                while off.load(std::sync::atomic::Ordering::Relaxed) == i64::MIN && t0.elapsed() < std::time::Duration::from_secs(1) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                if off.load(std::sync::atomic::Ordering::Relaxed) == i64::MIN {
                    tracing::warn!("ST 2110: no NIC clock offset yet; transmit threads read the NIC clock directly until there is");
                }
                Some(off)
            }
            false => None,
        };
        let mut threads = Vec::new();
        for (i, &cpu) in cpus.iter().enumerate() {
            let (tx, rx) = std::sync::mpsc::channel();
            let (up_tx, up_rx) = std::sync::mpsc::channel::<Result<(), String>>();
            let pool = crate::tx::dpdk::Pool(pool);
            let busy_ns = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let busy = busy_ns.clone();
            let clock = clock.clone();
            std::thread::Builder::new()
                .name(format!("st2110-tx{i}"))
                .spawn(move || {
                    if !pin_to(cpu) {
                        let _ = up_tx.send(Err(format!("cannot pin transmit thread to CPU {cpu}")));
                        return;
                    }
                    if unsafe { roc_dpdk_thread_register() } != 0 {
                        let _ = up_tx.send(Err(format!("rte_thread_register failed for CPU {cpu}")));
                        return;
                    }
                    let _ = up_tx.send(Ok(()));
                    crate::tx::dpdk::run(pool, clock_port, hw, clock, ts_gap, rx, busy)
                })
                .map_err(|e| format!("spawn transmit thread: {e}"))?;
            up_rx.recv().unwrap_or(Err("transmit thread exited".into()))?;
            threads.push(TxThread { cpu, cmds: tx, busy_ns, last: (0, std::time::Instant::now()), busy_pct: 0.0 });
        }
        tracing::info!(?cpus, tx_queues, mbufs = n, pool = %ops, hardware_pacing = hw, rate_pacing = rate.is_some(), ts_gap_ns = ts_gap, "ST 2110: transmit threads running");
        Ok(TxHandle { threads, placed: Vec::new(), ports: ports.to_vec(), macs, rate })
    }

    /// Port counters, on the control thread: on mlx5 a stats read goes
    /// through the kernel / firmware and can take milliseconds, which a
    /// receive worker must not spend (its queues stall), let alone under the
    /// status lock (every other worker waits for it).
    fn read_rx_counters(ports: &[u16], status: &Arc<Mutex<RxStatus>>) {
        let mut out = Vec::new();
        for &port in ports {
            let mut p = PortStatus::default();
            let mut up: c_int = 0;
            unsafe {
                roc_dpdk_port_stats(port, &mut p.ipackets, &mut p.imissed, &mut p.ierrors, &mut p.rx_nombuf);
                roc_dpdk_port_info(port, &mut p.ibytes, &mut p.obytes, &mut p.opackets, &mut p.oerrors, &mut up, &mut p.speed_mbps);
            }
            p.link_up = up != 0;
            out.push(p);
        }
        let mut st = status.lock();
        for (dst, src) in st.ports.iter_mut().zip(out) {
            dst.ipackets = src.ipackets;
            dst.imissed = src.imissed;
            dst.ierrors = src.ierrors;
            dst.rx_nombuf = src.rx_nombuf;
            dst.ibytes = src.ibytes;
            dst.obytes = src.obytes;
            dst.opackets = src.opackets;
            dst.oerrors = src.oerrors;
            dst.link_up = src.link_up;
            dst.speed_mbps = src.speed_mbps;
        }
    }

    fn read_tx_counters(ports: &[u16], status: &Arc<Mutex<RxStatus>>) {
        let mut out = Vec::new();
        for &p in ports {
            let (mut opk, mut oerr) = (0u64, 0u64);
            unsafe { roc_dpdk_tx_stats(p, &mut opk, &mut oerr) };
            let mut sched = std::collections::BTreeMap::new();
            for name in TX_PP_XSTATS {
                let c = CString::new(*name).expect("static name");
                let mut v = 0u64;
                if unsafe { roc_dpdk_xstat(p, c.as_ptr(), &mut v) } == 0 {
                    sched.insert(name.trim_start_matches("tx_pp_").to_string(), v);
                }
            }
            out.push((opk, oerr, sched));
        }
        let mut st = status.lock();
        if let Some(tx) = st.tx.as_mut() {
            for (i, (opk, oerr, sched)) in out.into_iter().enumerate() {
                if let Some(p) = tx.ports.get_mut(i) {
                    p.opackets = opk;
                    p.oerrors = oerr;
                    p.scheduler = sched;
                }
            }
        }
    }

    /// Receive worker `idx`. Worker 0 (`cfg` given) initialises EAL + ports
    /// and reports them on `ready`; the others get `ports` and report `[]`.
    /// Worker 0 also reads the port counters.
    fn run(
        idx: usize,
        cfg: Option<RxConfig>,
        ports: Vec<u16>,
        cmds: Receiver<RxCmd>,
        status: Arc<Mutex<RxStatus>>,
        ready: std::sync::mpsc::Sender<Result<Vec<u16>, String>>,
    ) {
        let _ports = match cfg {
            Some(cfg) => match init(&cfg) {
                Ok(p) => {
                    let mut s = status.lock();
                    s.ready = true;
                    s.ports = cfg
                        .pci
                        .iter()
                        .zip(&p)
                        .map(|(pci, &port)| {
                            let mut mac = [0u8; 6];
                            let mac = if unsafe { roc_dpdk_mac(port, mac.as_mut_ptr()) } == 0 {
                                mac.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
                            } else {
                                String::new()
                            };
                            PortStatus { pci: pci.clone(), mac, ..Default::default() }
                        })
                        .collect();
                    drop(s);
                    let _ = ready.send(Ok(p.clone()));
                    p
                }
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            },
            None => {
                let _ = ready.send(Ok(Vec::new()));
                ports
            }
        };
        let mut streams: Vec<Active> = Vec::new();
        let mut bufs: [Mbuf; BURST] = [std::ptr::null_mut(); BURST];
        let mut last_stats = Instant::now();
        let mut busy = Duration::ZERO;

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
                    let t = Instant::now();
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
                    busy += t.elapsed();
                }
                if s.last_publish.elapsed() >= PUBLISH_EVERY {
                    s.last_publish = Instant::now();
                    s.depay.publish();
                }
            }

            // Port counters are read on the control thread (`read_rx_counters`).
            let since = last_stats.elapsed();
            if since >= Duration::from_secs(1) {
                // try_lock: a worker never waits for the status lock (retried
                // on the next pass; the busy window grows until it gets it).
                if let Some(mut st) = status.try_lock() {
                    if let Some(w) = st.workers.get_mut(idx) {
                        w.streams = streams.len();
                        w.busy_pct = (busy.as_secs_f64() / since.as_secs_f64() * 1000.0).round() / 10.0;
                    }
                    busy = Duration::ZERO;
                    last_stats = Instant::now();
                }
            }
        }
        tracing::warn!(worker = idx, "ST 2110 receive thread stopped");
    }

    /// Start a stream, on the control thread. The receive thread starts
    /// polling the (still empty) queue first; then the flow rules go in, so
    /// no packet waits in the ring for a poller.
    fn start_stream(
        ports: &[u16],
        igmp_join: bool,
        free_queues: &mut Vec<u16>,
        worker: usize,
        rx_tx: &std::sync::mpsc::Sender<RxCmd>,
        spec: StreamSpec,
        depay: Box<dyn Depacketizer>,
    ) -> Result<Running, String> {
        let key = spec.key();
        let mut legs = Vec::new();
        for (index, l) in spec.legs.iter().enumerate() {
            if l.is_none() {
                continue;
            }
            match ports.get(index) {
                Some(&port) => legs.push(Leg { index, port }),
                None => tracing::warn!(device = key.0, leg = index, "ST 2110: no port for leg; ignored"),
            }
        }
        if legs.is_empty() {
            return Err("no routed legs".into());
        }
        let queue = free_queues.pop().ok_or("no free RX queue (raise st2110.queues)")?;
        let active = Active { key, queue, legs: legs.clone(), depay, last_publish: Instant::now() };
        if rx_tx.send(RxCmd::Add(active)).is_err() {
            free_queues.push(queue);
            return Err("receive thread is gone".into());
        }
        let mut run = Running { key, queue, worker, legs, flows: Vec::new() };

        let t0 = Instant::now();
        for leg in run.legs.clone() {
            let Some(l) = &spec.legs[leg.index] else { continue };
            let mut err = ErrBuf::new();
            let src = l.source.map(|s| u32::from(s).to_be()).unwrap_or(0);
            let flow = unsafe {
                roc_dpdk_flow_add(leg.port, queue, u32::from(l.group).to_be(), src, l.port, err.ptr(), 512)
            };
            if flow.is_null() {
                let e = format!("leg {} flow rule: {}", leg.index, err.text());
                stop_stream(run, rx_tx, free_queues);
                return Err(e);
            }
            run.flows.push(Flow { port: leg.port, flow, _join: if igmp_join { kernel_join(l) } else { None } });
        }
        tracing::info!(
            device = key.0,
            queue,
            legs = run.legs.len(),
            kind = ?key.1,
            worker,
            format = %spec.describe(),
            setup_ms = t0.elapsed().as_millis() as u64,
            "ST 2110: receive started"
        );
        Ok(run)
    }

    /// Stop a stream, on the control thread: steering off, take it back from
    /// the receive thread, drain its queue.
    fn stop_stream(run: Running, rx_tx: &std::sync::mpsc::Sender<RxCmd>, free_queues: &mut Vec<u16>) {
        for f in &run.flows {
            let mut err = ErrBuf::new();
            if unsafe { roc_dpdk_flow_del(f.port, f.flow, err.ptr(), 512) } != 0 {
                tracing::warn!(port = f.port, error = %err.text(), "ST 2110: flow destroy failed");
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let active = if rx_tx.send(RxCmd::Remove { key: run.key, reply: tx }).is_ok() {
            rx.recv().ok().flatten()
        } else {
            None
        };
        // Drain what is still queued so the next user of this queue starts clean.
        let mut bufs: [Mbuf; BURST] = [std::ptr::null_mut(); BURST];
        for leg in &run.legs {
            for _ in 0..1024 {
                let n = unsafe { roc_dpdk_rx(leg.port, run.queue, bufs.as_mut_ptr(), BURST as u16) };
                if n == 0 {
                    break;
                }
                unsafe { roc_dpdk_free_bulk(bufs.as_mut_ptr(), n as u32) };
            }
        }
        if let Some(mut a) = active {
            a.depay.stopped();
        }
        tracing::info!(device = run.key.0, kind = ?run.key.1, "ST 2110: receive stopped");
        free_queues.push(run.queue);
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
