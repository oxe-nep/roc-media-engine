//! MXL fabrics between hosts: a sender ([`Link`], the initiator) reads a flow
//! in its local MXL domain and writes each grain (or batch of audio samples)
//! straight into the same flow in the receiver's domain ([`Target`]). Both
//! ends use `libmxl-fabrics` from the MXL SDK (libfabric: TCP, verbs, EFA,
//! shm), loaded at run time like `libmxl.so`.
//!
//! A target only takes one flow layout, so the receiver makes one target per
//! flow on request: the sender asks over a small control connection
//! ([`proto`]) with the flow's definition and gets the target's info back.
//! When the sent stream changes format (a new flow), the sender asks again
//! and the receiver adds a target for that flow too.

pub mod ffi;
pub mod proto;

use std::ffi::{c_char, c_int, CStr, CString};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
pub use ffi::Fabrics;

pub type Api = Arc<mxl::MxlApi>;

/// The loaded libraries (`libmxl.so` and `libmxl-fabrics.so`).
#[derive(Clone)]
pub struct Sdk {
    pub api: Api,
    pub fab: Arc<Fabrics>,
}

// SAFETY: the bindings' API table holds a raw pointer (a library global),
// so it is not marked thread-safe; the MXL API is thread-safe at the instance
// level, and every handle made through it stays with one thread.
unsafe impl Send for Sdk {}
unsafe impl Sync for Sdk {}

impl Sdk {
    /// Load `libmxl.so`, then `libmxl-fabrics.so` (`fabrics`, or found next
    /// to `libmxl.so`).
    pub fn load(libmxl: &std::path::Path, fabrics: Option<&std::path::Path>) -> Result<Sdk> {
        let api = mxl::load_api(libmxl).map_err(|e| anyhow!("loading {}: {e}", libmxl.display()))?;
        let path = match fabrics {
            Some(p) => p.to_path_buf(),
            None => Fabrics::find_next_to(libmxl).ok_or_else(|| anyhow!("libmxl-fabrics.so not found next to {}", libmxl.display()))?,
        };
        Ok(Sdk { api, fab: Arc::new(Fabrics::load(&path)?) })
    }
}

// mxlStatus values (bindgen gives the enum a different integer type per
// platform: compare as i64).
const OK: i64 = 0;
const TOO_LATE: i64 = 3;
const TOO_EARLY: i64 = 4;
const TIMEOUT: i64 = 7;
const INTERRUPTED: i64 = 1025;
const NOT_READY: i64 = 1029;

fn status_name(s: i64) -> &'static str {
    match s {
        0 => "OK",
        1 => "unknown error",
        2 => "flow not found",
        3 => "too late",
        4 => "too early",
        5 => "invalid flow reader",
        6 => "invalid flow writer",
        7 => "timeout",
        8 => "invalid argument",
        9 => "conflict",
        10 => "permission denied",
        11 => "flow invalid",
        1024 => "string too short",
        1025 => "interrupted",
        1026 => "no fabric",
        1027 => "invalid state",
        1028 => "internal error",
        1029 => "not ready",
        1030 => "not found",
        1031 => "exists",
        1032 => "unsupported operation",
        _ => "error",
    }
}

fn check(s: i64, what: &str) -> Result<()> {
    if s == OK {
        Ok(())
    } else {
        Err(anyhow!("{what}: {} ({s})", status_name(s)))
    }
}

/// Which local interface a link or target uses.
#[derive(Clone, Debug, Default)]
pub struct IfaceSpec {
    /// Local address to bind (e.g. the IP on the link to the other host).
    /// Empty: the best interface found.
    pub node: Option<String>,
    /// Local service (port for tcp/verbs). Initiators need none.
    pub service: Option<String>,
    /// `tcp`, `verbs`, `efa`, `shm`; empty: the best available
    /// (EFA > verbs > TCP > shm).
    pub provider: Option<String>,
}

struct Iface {
    provider: c_int,
    caps: ffi::InterfaceCaps,
    node: Option<CString>,
    service: Option<CString>,
}

impl Iface {
    fn config(&self) -> ffi::InterfaceConfig {
        ffi::InterfaceConfig {
            version: ffi::API_VERSION,
            provider: self.provider,
            caps: self.caps,
            address: ffi::EndpointAddress {
                node: self.node.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                service: self.service.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            },
            attr: std::ptr::null(),
        }
    }

    fn blocking(&self) -> bool {
        self.caps.flags & ffi::CAP_BLOCKING != 0
    }
}

fn provider_priority(p: c_int) -> u8 {
    match p {
        ffi::PROVIDER_EFA => 4,
        ffi::PROVIDER_VERBS => 3,
        ffi::PROVIDER_TCP => 2,
        ffi::PROVIDER_SHM => 1,
        _ => 0,
    }
}

/// An MXL instance on a domain plus a fabrics instance on it. Each link and
/// target has its own, as the SDK's tools do (one per process).
struct Domain {
    api: Api,
    fab: Arc<Fabrics>,
    inst: mxl_sys::Instance,
    finst: ffi::FabricsInstance,
}

impl Domain {
    fn open(sdk: &Sdk, domain: &str) -> Result<Domain> {
        let (api, fab) = (&sdk.api, &sdk.fab);
        let d = CString::new(domain)?;
        let opts = CString::new("")?;
        // SAFETY: valid C strings; the instance is destroyed in Drop.
        let inst = unsafe { api.create_instance(d.as_ptr(), opts.as_ptr()) };
        if inst.is_null() {
            bail!("MXL domain {domain} not opened");
        }
        let mut dom = Domain { api: api.clone(), fab: fab.clone(), inst, finst: std::ptr::null_mut() };
        let mut finst = std::ptr::null_mut();
        // SAFETY: `inst` is a live instance; no options.
        check(unsafe { (fab.create_instance)(inst, std::ptr::null(), &mut finst) } as i64, "fabrics instance")?;
        dom.finst = finst;
        Ok(dom)
    }

    /// The interface to use: the best one matching `spec`.
    fn select(&self, spec: &IfaceSpec) -> Result<Iface> {
        let node = spec.node.as_deref().filter(|s| !s.is_empty()).map(CString::new).transpose()?;
        let mut provider = ffi::PROVIDER_ANY;
        if let Some(p) = spec.provider.as_deref().filter(|s| !s.is_empty() && *s != "auto") {
            let c = CString::new(p)?;
            // SAFETY: valid C string and out pointer.
            check(unsafe { (self.fab.provider_from_string)(c.as_ptr(), &mut provider) } as i64, &format!("provider `{p}`"))?;
        }
        let query = ffi::InterfaceConfig {
            version: ffi::API_VERSION,
            provider,
            caps: ffi::InterfaceCaps { version: ffi::API_VERSION, flags: 0, max_message_size: 0 },
            address: ffi::EndpointAddress { node: node.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()), service: std::ptr::null() },
            attr: std::ptr::null(),
        };
        let filtering = node.is_some() || provider != ffi::PROVIDER_ANY;
        let mut list: *mut ffi::InterfaceList = std::ptr::null_mut();
        // SAFETY: live fabrics instance; the list is freed below.
        let s = unsafe { (self.fab.get_interfaces)(self.finst, if filtering { &query } else { std::ptr::null() }, &mut list) } as i64;
        check(s, "listing fabric interfaces")?;
        let mut best: Option<(c_int, ffi::InterfaceCaps, Option<CString>)> = None;
        let mut e = list;
        while !e.is_null() {
            // SAFETY: entries of the list the library returned, until `next` is null.
            let entry = unsafe { &*e };
            let i = &entry.interface;
            if best.as_ref().is_none_or(|b| provider_priority(i.provider) > provider_priority(b.0)) {
                let addr = (!i.address.node.is_null()).then(|| unsafe { CStr::from_ptr(i.address.node) }.to_owned());
                best = Some((i.provider, i.caps, addr));
            }
            e = entry.next;
        }
        if !list.is_null() {
            // SAFETY: the list from get_interfaces, freed once.
            unsafe { (self.fab.free_interface_list)(list) };
        }
        let (provider, caps, found_node) = best.ok_or_else(|| {
            anyhow!("no fabric interface{}", spec.node.as_deref().map(|n| format!(" on {n}")).unwrap_or_default())
        })?;
        let service = spec.service.as_deref().filter(|s| !s.is_empty()).map(CString::new).transpose()?;
        Ok(Iface { provider, caps, node: node.or(found_node), service })
    }
}

impl Drop for Domain {
    fn drop(&mut self) {
        // SAFETY: both were created in `open` and are destroyed once, the
        // fabrics instance first (it was made from the MXL instance).
        unsafe {
            if !self.finst.is_null() {
                (self.fab.destroy_instance)(self.finst);
            }
            self.api.destroy_instance(self.inst);
        }
    }
}

/// Counters of one link or target (read by status pages).
#[derive(Default)]
pub struct Counters {
    /// Grains (video) or transfers / commits (audio).
    pub transfers: AtomicU64,
    /// Audio samples per channel.
    pub samples: AtomicU64,
    /// The sender fell behind the flow and skipped ahead.
    pub skips: AtomicU64,
    /// Transfers that did not complete in time.
    pub stalls: AtomicU64,
    /// Unix ms of the last transfer.
    pub last_ms: AtomicU64,
}

impl Counters {
    fn done(&self, samples: u64) {
        self.transfers.fetch_add(1, Ordering::Relaxed);
        self.samples.fetch_add(samples, Ordering::Relaxed);
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        self.last_ms.store(ms, Ordering::Relaxed);
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "transfers": self.transfers.load(Ordering::Relaxed),
            "samples": self.samples.load(Ordering::Relaxed),
            "skips": self.skips.load(Ordering::Relaxed),
            "stalls": self.stalls.load(Ordering::Relaxed),
            "last_ms": self.last_ms.load(Ordering::Relaxed),
        })
    }
}

fn is_discrete(cfg: &mxl_sys::FlowConfigInfo) -> bool {
    let f = cfg.common.format as i64;
    f == mxl_sys::MXL_DATA_FORMAT_VIDEO as i64 || f == mxl_sys::MXL_DATA_FORMAT_DATA as i64
}

/// The sending end for one flow: a reader on the local flow and an
/// initiator connected to one receiver's target for that flow.
pub struct Link {
    dom: Domain,
    reader: mxl_sys::FlowReader,
    init: ffi::Initiator,
    info: ffi::TargetInfo,
    target_added: bool,
    iface: Iface,
    config: mxl_sys::FlowConfigInfo,
    pub flow: String,
}

// SAFETY: the handles are used by one thread at a time (the link moves to
// its sending thread); the SDK allows that.
unsafe impl Send for Link {}

impl Link {
    /// Read flow `flow` in `domain` and connect to the target described by
    /// `target_info` (from the receiver). Waits up to `connect` for the
    /// connection.
    pub fn open(sdk: &Sdk, domain: &str, flow: &str, target_info: &str, spec: &IfaceSpec, connect: Duration) -> Result<Link> {
        let api = &sdk.api;
        let dom = Domain::open(sdk, domain)?;
        let iface = dom.select(&IfaceSpec { service: None, ..spec.clone() })?;
        let id = CString::new(flow)?;
        let opts = CString::new("")?;
        let mut reader = std::ptr::null_mut();
        // SAFETY: live instance, valid strings; released in Drop.
        check(unsafe { api.create_flow_reader(dom.inst, id.as_ptr(), opts.as_ptr(), &mut reader) } as i64, &format!("reader on {flow}"))?;
        let mut link = Link {
            dom,
            reader,
            init: std::ptr::null_mut(),
            info: std::ptr::null_mut(),
            target_added: false,
            iface,
            // SAFETY: plain C data, filled in below.
            config: unsafe { std::mem::zeroed() },
            flow: flow.to_string(),
        };
        // SAFETY: live reader; out struct.
        check(unsafe { api.flow_reader_get_config_info(link.reader, &mut link.config) } as i64, "flow info")?;
        let fab = link.dom.fab.clone();
        let mut init = std::ptr::null_mut();
        // SAFETY: live fabrics instance; destroyed in Drop.
        check(unsafe { (fab.create_initiator)(link.dom.finst, &mut init) } as i64, "initiator")?;
        link.init = init;
        let cfg = ffi::InitiatorConfig { version: ffi::API_VERSION, interface: link.iface.config(), reader: link.reader };
        // SAFETY: config points at strings `link.iface` owns, alive for the call.
        check(unsafe { (fab.initiator_setup)(link.init, &cfg, std::ptr::null()) } as i64, "initiator setup")?;
        let ti = CString::new(target_info)?;
        let mut info = std::ptr::null_mut();
        // SAFETY: valid string; freed in Drop.
        check(unsafe { (fab.target_info_from_string)(ti.as_ptr(), &mut info) } as i64, "target info")?;
        link.info = info;
        // SAFETY: live initiator and target info.
        check(unsafe { (fab.initiator_add_target)(link.init, link.info) } as i64, "adding the target")?;
        link.target_added = true;
        if !link.settle(connect)? {
            bail!("the receiver did not connect within {} s", connect.as_secs());
        }
        Ok(link)
    }

    pub fn is_video(&self) -> bool {
        is_discrete(&self.config)
    }

    /// Grain rate (video) or sample rate (audio).
    pub fn rate(&self) -> (i64, i64) {
        (self.config.common.grainRate.numerator, self.config.common.grainRate.denominator)
    }

    fn progress(&self, ms: u16) -> i64 {
        // SAFETY: live initiator.
        unsafe {
            if self.iface.blocking() {
                (self.dom.fab.initiator_make_progress_blocking)(self.init, ms) as i64
            } else {
                let s = (self.dom.fab.initiator_make_progress_non_blocking)(self.init) as i64;
                if s == NOT_READY {
                    std::thread::sleep(Duration::from_micros(200));
                }
                s
            }
        }
    }

    /// Make progress until nothing is pending (`true`) or `limit` passes
    /// (`false`).
    fn settle(&self, limit: Duration) -> Result<bool> {
        let deadline = Instant::now() + limit;
        loop {
            match self.progress(10) {
                OK => return Ok(true),
                NOT_READY | INTERRUPTED if Instant::now() < deadline => continue,
                NOT_READY | INTERRUPTED => return Ok(false),
                s => return check(s, "fabric progress").map(|_| false),
            }
        }
    }

    /// Queue a transfer (`f` returns its status) and wait for it. `Ok(false)`:
    /// it did not complete within 2 s.
    fn transfer(&self, f: impl Fn() -> i64) -> Result<bool> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match f() {
                OK => break,
                NOT_READY if Instant::now() < deadline => {
                    let s = self.progress(10);
                    if s != OK && s != NOT_READY && s != INTERRUPTED {
                        check(s, "fabric progress")?;
                    }
                }
                NOT_READY => return Ok(false),
                s => check(s, "transfer")?,
            }
        }
        self.settle(Duration::from_secs(2))
    }

    /// Send the flow until `stop()` says so (checked between grains and at
    /// least every 200 ms). An error means the link is broken.
    pub fn run(&mut self, stop: &dyn Fn() -> bool, n: &Counters) -> Result<()> {
        if self.is_video() {
            self.run_grains(stop, n)
        } else {
            self.run_samples(stop, n)
        }
    }

    fn run_grains(&mut self, stop: &dyn Fn() -> bool, n: &Counters) -> Result<()> {
        let api = self.dom.api.clone();
        let fab = self.dom.fab.clone();
        let rate = self.config.common.grainRate;
        // SAFETY: plain function of the rate.
        let mut index = unsafe { api.get_current_index(&rate) };
        let mut stalls = 0;
        while !stop() {
            // SAFETY: plain C data, filled in by the call.
            let mut gi: mxl_sys::GrainInfo = unsafe { std::mem::zeroed() };
            let mut payload = std::ptr::null_mut();
            // SAFETY: live reader; waits at most 200 ms.
            let s = unsafe { api.flow_reader_get_grain(self.reader, index, 200_000_000, &mut gi, &mut payload) } as i64;
            match s {
                OK => {}
                TOO_LATE => {
                    n.skips.fetch_add(1, Ordering::Relaxed);
                    index = unsafe { api.get_current_index(&rate) };
                    continue;
                }
                TOO_EARLY => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                TIMEOUT => continue,
                s => check(s, &format!("reading grain {index}"))?,
            }
            let end = if gi.flags & mxl_sys::MXL_GRAIN_FLAG_INVALID != 0 { 0 } else { gi.validSlices };
            let (init, i) = (self.init, index);
            // SAFETY: live initiator; the grain is in the registered flow.
            if self.transfer(|| unsafe { (fab.initiator_transfer_grain)(init, i, 0, end) } as i64)? {
                stalls = 0;
                n.done(0);
            } else {
                n.stalls.fetch_add(1, Ordering::Relaxed);
                stalls += 1;
                if stalls >= 10 {
                    bail!("the receiver stopped taking grains");
                }
            }
            index += 1;
        }
        Ok(())
    }

    fn run_samples(&mut self, stop: &dyn Fn() -> bool, n: &Counters) -> Result<()> {
        let api = self.dom.api.clone();
        let fab = self.dom.fab.clone();
        let rate = self.config.common.grainRate;
        // Batches of the flow's sync hint, at least 1 ms and at most 50 ms.
        let per_ms = (rate.numerator / rate.denominator.max(1) / 1000).max(1) as usize;
        let batch = (self.config.common.maxSyncBatchSizeHint as usize).clamp(per_ms, per_ms * 50);
        let head = || {
            // SAFETY: live reader; out struct.
            let mut rt: mxl_sys::FlowRuntimeInfo = unsafe { std::mem::zeroed() };
            unsafe { api.flow_reader_get_runtime_info(self.reader, &mut rt) };
            rt.headIndex
        };
        let mut index = head();
        let mut stalls = 0;
        while !stop() {
            // SAFETY: plain C data, filled in by the call.
            let mut slice: mxl_sys::WrappedMultiBufferSlice = unsafe { std::mem::zeroed() };
            // SAFETY: live reader.
            let s = unsafe { api.flow_reader_get_samples_non_blocking(self.reader, index, batch, &mut slice) } as i64;
            match s {
                OK => {}
                TOO_LATE => {
                    n.skips.fetch_add(1, Ordering::Relaxed);
                    index = head();
                    continue;
                }
                TOO_EARLY | TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                s => check(s, &format!("reading samples at {index}"))?,
            }
            let (init, i) = (self.init, index);
            // SAFETY: live initiator; the samples are in the registered flow.
            if self.transfer(|| unsafe { (fab.initiator_transfer_samples)(init, i, batch) } as i64)? {
                stalls = 0;
                n.done(batch as u64);
            } else {
                n.stalls.fetch_add(1, Ordering::Relaxed);
                stalls += 1;
                if stalls >= 10 {
                    bail!("the receiver stopped taking samples");
                }
            }
            index += batch as u64;
            // SAFETY: plain function of the rate.
            let wait = unsafe { api.get_ns_until_index(index, &rate) };
            std::thread::sleep(Duration::from_nanos(wait.min(100_000_000)));
        }
        Ok(())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let fab = self.dom.fab.clone();
        // SAFETY: each handle was created in `open` and is released once.
        unsafe {
            if self.target_added {
                (fab.initiator_remove_target)(self.init, self.info);
                let _ = self.settle(Duration::from_millis(500));
            }
            if !self.info.is_null() {
                (fab.free_target_info)(self.info);
            }
            if !self.init.is_null() {
                (fab.destroy_initiator)(self.dom.finst, self.init);
            }
            if !self.reader.is_null() {
                self.dom.api.release_flow_reader(self.dom.inst, self.reader);
            }
        }
    }
}

/// The receiving end for one flow: a writer on the flow in the local domain
/// (created from the sender's definition) and a target its initiator writes
/// grains into.
pub struct Target {
    dom: Domain,
    writer: mxl_sys::FlowWriter,
    target: ffi::Target,
    info: ffi::TargetInfo,
    iface: Iface,
    config: mxl_sys::FlowConfigInfo,
    /// What a sender needs to connect ([`Link::open`]).
    pub info_string: String,
    /// The flow existed already in the domain.
    pub reused: bool,
}

// SAFETY: as for `Link`.
unsafe impl Send for Target {}

impl Target {
    /// Make (or open) the flow `flow_def` in `domain` and a target for it on
    /// `spec` (node and service: where the sender connects).
    pub fn open(sdk: &Sdk, domain: &str, flow_def: &str, spec: &IfaceSpec) -> Result<Target> {
        let api = &sdk.api;
        let dom = Domain::open(sdk, domain)?;
        let iface = dom.select(spec)?;
        let def = CString::new(flow_def)?;
        let mut writer = std::ptr::null_mut();
        // SAFETY: plain C data, filled in by the call.
        let mut config: mxl_sys::FlowConfigInfo = unsafe { std::mem::zeroed() };
        let mut created = false;
        // SAFETY: live instance, valid definition; released in Drop.
        let s = unsafe { api.create_flow_writer(dom.inst, def.as_ptr(), std::ptr::null(), &mut writer, &mut config, &mut created) } as i64;
        check(s, "flow writer")?;
        let mut t = Target {
            dom,
            writer,
            target: std::ptr::null_mut(),
            info: std::ptr::null_mut(),
            iface,
            config,
            info_string: String::new(),
            reused: !created,
        };
        let fab = t.dom.fab.clone();
        let mut target = std::ptr::null_mut();
        // SAFETY: live fabrics instance; destroyed in Drop.
        check(unsafe { (fab.create_target)(t.dom.finst, &mut target) } as i64, "target")?;
        t.target = target;
        let cfg = ffi::TargetConfig { version: ffi::API_VERSION, interface: t.iface.config(), writer: t.writer };
        let mut info = std::ptr::null_mut();
        // SAFETY: config points at strings `t.iface` owns, alive for the call.
        check(unsafe { (fab.target_setup)(t.target, &cfg, std::ptr::null(), &mut info) } as i64, "target setup")?;
        t.info = info;
        let mut len = 0usize;
        // SAFETY: size query, then a buffer of that size.
        unsafe {
            check((fab.target_info_to_string)(t.info, std::ptr::null_mut(), &mut len) as i64, "target info size")?;
            let mut buf = vec![0u8; len.max(1)];
            check((fab.target_info_to_string)(t.info, buf.as_mut_ptr() as *mut c_char, &mut len) as i64, "target info")?;
            let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
            t.info_string = String::from_utf8_lossy(&buf[..end]).into_owned();
        }
        Ok(t)
    }

    pub fn is_video(&self) -> bool {
        is_discrete(&self.config)
    }

    /// Commit what senders write until `stop()` says so (checked at least
    /// every 200 ms). An error means the target is broken.
    pub fn run(&mut self, stop: &dyn Fn() -> bool, n: &Counters) -> Result<()> {
        let api = self.dom.api.clone();
        let fab = self.dom.fab.clone();
        let video = self.is_video();
        while !stop() {
            let mut index = 0u64;
            let mut count = 0usize;
            // SAFETY: live target; waits at most 200 ms.
            let s = unsafe {
                match (video, self.iface.blocking()) {
                    (true, true) => (fab.target_read_grain)(self.target, 200, &mut index),
                    (true, false) => (fab.target_read_grain_non_blocking)(self.target, &mut index),
                    (false, true) => (fab.target_read_samples)(self.target, 200, &mut index, &mut count),
                    (false, false) => (fab.target_read_samples_non_blocking)(self.target, &mut index, &mut count),
                }
            } as i64;
            match s {
                OK => {}
                TIMEOUT | NOT_READY | INTERRUPTED => {
                    if !self.iface.blocking() {
                        std::thread::sleep(Duration::from_micros(500));
                    }
                    continue;
                }
                s => check(s, "waiting for data")?,
            }
            // The sender already wrote the grain (header and payload) or the
            // samples: open and commit to publish them to local readers.
            // SAFETY: live writer; plain C out structs.
            unsafe {
                if video {
                    let mut gi: mxl_sys::GrainInfo = std::mem::zeroed();
                    let mut payload = std::ptr::null_mut();
                    check(api.flow_writer_open_grain(self.writer, index, &mut gi, &mut payload) as i64, "opening grain")?;
                    check(api.flow_writer_commit_grain(self.writer, &gi) as i64, "committing grain")?;
                    n.done(0);
                } else {
                    let mut slice: mxl_sys::MutableWrappedMultiBufferSlice = std::mem::zeroed();
                    check(api.flow_writer_open_samples(self.writer, index, count, &mut slice) as i64, "opening samples")?;
                    check(api.flow_writer_commit_samples(self.writer) as i64, "committing samples")?;
                    n.done(count as u64);
                }
            }
        }
        Ok(())
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        let fab = self.dom.fab.clone();
        // SAFETY: each handle was created in `open` and is released once.
        unsafe {
            if !self.target.is_null() {
                (fab.destroy_target)(self.dom.finst, self.target);
            }
            if !self.info.is_null() {
                (fab.free_target_info)(self.info);
            }
            if !self.writer.is_null() {
                self.dom.api.release_flow_writer(self.dom.inst, self.writer);
            }
        }
    }
}
