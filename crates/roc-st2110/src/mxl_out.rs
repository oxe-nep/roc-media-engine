//! MXL output: the `mxl-publish` module, which publishes a received ST 2110
//! input (`in:N`) or what a sender sends (`out:N`, e.g. a multiviewer) as MXL
//! flows (EBU DMF Media eXchange Layer) in a shared-memory domain, so other
//! processes on this host can read them without going through the network
//! (and MXL fabrics can carry them to another host). Also the SDK instance
//! the MXL source ([`crate::mxl_in`]) uses.
//!
//! Video goes out as `video/v210` grains, audio as a continuous
//! `audio/float32` flow. Grain and sample indices come from the RTP
//! timestamps, unrolled to TAI with the host clock as MXL's timing model
//! asks, so a reader sees each frame at the time it was captured. The receive
//! workers and transmit threads only hand over a shared frame reference (or a
//! copy of a 5 ms audio chunk), and only while a module publishes them;
//! converting and writing happen on the module's thread, off the reserved
//! CPUs. Flow ids depend only on the node and the stream, so they stay the
//! same across restarts and when a module is removed and added again.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, LazyLock, OnceLock};
use std::thread::JoinHandle;

use parking_lot::{Mutex, RwLock};
use roc_config::MxlConfig;
use serde_json::{json, Value};

use crate::audio::MON_CHANNELS;
use crate::format::VideoFormat;
use crate::tx::FrameRef;

const MAX_DEVICES: usize = 256;
/// Frames waiting for the writer thread; more are dropped (and counted).
const VIDEO_QUEUE: usize = 4;
const AUDIO_QUEUE: usize = 64;

/// What a publish module publishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Published {
    /// What ST 2110 receiver device N gets.
    Input(u32),
    /// What sender device N sends.
    Output(u32),
}

impl Published {
    pub(crate) fn parse(s: &str) -> Option<Published> {
        let s = s.trim();
        let (role, n) = s.split_once(':')?;
        let n: u32 = n.trim().parse().ok().filter(|n| (*n as usize) < MAX_DEVICES)?;
        match role.trim() {
            "in" => Some(Published::Input(n)),
            "out" => Some(Published::Output(n)),
            _ => None,
        }
    }

    fn role(self) -> &'static str {
        match self {
            Published::Input(_) => "rx",
            Published::Output(_) => "tx",
        }
    }

    pub(crate) fn device(self) -> u32 {
        match self {
            Published::Input(n) | Published::Output(n) => n,
        }
    }
}

impl std::fmt::Display for Published {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Published::Input(n) => write!(f, "in:{n}"),
            Published::Output(n) => write!(f, "out:{n}"),
        }
    }
}

/// Per device: is its input / its sender's output published? (Checked per
/// frame on the receive worker / transmit thread.)
static WANTED_IN: [AtomicBool; MAX_DEVICES] = [const { AtomicBool::new(false) }; MAX_DEVICES];
static WANTED_OUT: [AtomicBool; MAX_DEVICES] = [const { AtomicBool::new(false) }; MAX_DEVICES];
/// The running publishers, by what they publish (at most one each: the flow
/// ids depend on it).
static PUBLISHERS: LazyLock<RwLock<HashMap<Published, Publisher>>> = LazyLock::new(Default::default);

struct Started {
    instance: Arc<mxl::MxlInstance>,
    domain: String,
    seed: String,
    label_prefix: String,
    library: std::path::PathBuf,
    fabrics_library: Option<std::path::PathBuf>,
}

/// The SDK on the domain, once MXL has started.
static STARTED: OnceLock<Started> = OnceLock::new();

/// The SDK instance and domain directory, once MXL has started.
pub(crate) fn instance() -> Option<(Arc<mxl::MxlInstance>, &'static str)> {
    STARTED.get().map(|s| (s.instance.clone(), s.domain.as_str()))
}

/// The SDK with MXL fabrics (`libmxl-fabrics.so` is loaded on first use).
pub(crate) fn fabric_sdk() -> Result<roc_mxl_fabric::Sdk, String> {
    static SDK: OnceLock<Result<roc_mxl_fabric::Sdk, String>> = OnceLock::new();
    let st = STARTED.get().ok_or("MXL is not running (st2110.mxl in the config)")?;
    SDK.get_or_init(|| {
        let r = roc_mxl_fabric::Sdk::load(&st.library, st.fabrics_library.as_deref()).map_err(|e| e.to_string());
        match &r {
            Ok(sdk) => tracing::info!(library = %sdk.fab.path.display(), "MXL fabrics loaded"),
            Err(e) => tracing::error!(error = %e, "MXL fabrics not loaded"),
        }
        r
    })
    .clone()
}

/// The flows publish module of `what` writes now: (video, audio), if any.
pub(crate) fn current_flows(what: Published) -> Option<(Option<String>, Option<String>)> {
    let pubs = PUBLISHERS.read();
    let s = pubs.get(&what)?.stats.lock();
    Some((s.video_flow.clone(), s.audio_flow.clone()))
}

/// Flow `id`'s definition (JSON) from the domain.
pub(crate) fn flow_def(id: &str) -> Result<String, String> {
    let st = STARTED.get().ok_or("MXL is not running")?;
    st.instance.get_flow_def(id).map_err(|e| format!("flow {id}: {e}"))
}

/// Does flow `id` exist in the domain?
pub(crate) fn flow_exists(_inst: &mxl::MxlInstance, id: &str) -> bool {
    STARTED.get().is_some_and(|s| std::path::Path::new(&s.domain).join(format!("{id}.mxl-flow")).is_dir())
}

/// Flows this engine writes: (flow id, publish module id).
pub(crate) fn own_flows() -> Vec<(String, String)> {
    let mut ids = Vec::new();
    for p in PUBLISHERS.read().values() {
        let s = p.stats.lock();
        for f in [&s.video_flow, &s.audio_flow].into_iter().flatten() {
            ids.push((f.clone(), p.module.clone()));
        }
    }
    ids
}

#[derive(Clone)]
struct Publisher {
    module: String,
    tx: SyncSender<Msg>,
    stats: Arc<Mutex<Stats>>,
}

enum Msg {
    Video { fmt: VideoFormat, rtp_ts: u32, frame: FrameRef },
    Audio { rtp_ts: u32, rate: u32, channels: usize, pcm: Vec<i32> },
}

#[derive(Default)]
struct Stats {
    video_flow: Option<String>,
    audio_flow: Option<String>,
    video_format: Option<String>,
    grains: u64,
    /// Frames whose grain index was not after the last one written.
    grains_repeated_index: u64,
    samples: u64,
    dropped_video: u64,
    dropped_audio: u64,
    /// Frames/chunks without a plausible PTP time: written at "now".
    untimed: u64,
    errors: u64,
    last_error: Option<String>,
}

/// Load the SDK and open the domain; then the config's `inputs` and `outputs`
/// become publish modules (`mxl-in-N`, `mxl-out-N`) unless the engine already
/// restored them. Errors are logged; the engine runs on without MXL.
pub fn start(cfg: &MxlConfig, seed: &str, label_prefix: &str) {
    if let Err(e) = try_start(cfg, seed, label_prefix) {
        tracing::error!(error = %e, "MXL not started");
        return;
    }
    let wanted = cfg
        .inputs
        .iter()
        .map(|n| (format!("mxl-in-{n}"), Published::Input(*n)))
        .chain(cfg.outputs.iter().map(|n| (format!("mxl-out-{n}"), Published::Output(*n))));
    for (id, what) in wanted {
        let taken = PUBLISHERS.read().contains_key(&what);
        if taken || crate::module::exists(&id) {
            continue;
        }
        if let Err(e) = crate::module::create(Some(&id), "mxl-publish", json!({ "stream": what.to_string() })) {
            tracing::warn!(module = %id, error = %e, "MXL publish from the config not started");
        }
    }
}

fn try_start(cfg: &MxlConfig, seed: &str, label_prefix: &str) -> anyhow::Result<()> {
    std::fs::create_dir_all(&cfg.domain)?;
    let domain = cfg.domain.to_string_lossy().to_string();
    let api = mxl::load_api(&cfg.library).map_err(|e| anyhow::anyhow!("loading {}: {e}", cfg.library.display()))?;
    let instance = Arc::new(mxl::MxlInstance::new(api, &domain, "").map_err(|e| anyhow::anyhow!("domain {domain}: {e}"))?);
    tracing::info!(domain = %domain, "MXL started");
    let _ = STARTED.set(Started {
        instance,
        domain,
        seed: seed.to_string(),
        label_prefix: label_prefix.to_string(),
        library: cfg.library.clone(),
        fabrics_library: cfg.fabrics_library.clone(),
    });
    Ok(())
}

/// The `mxl-publish` module: one writer thread for one input or output.
pub struct MxlPublish {
    what: Published,
    stats: Arc<Mutex<Stats>>,
    thread: Option<JoinHandle<()>>,
}

fn stream_arg(config: &Value) -> Result<Published, String> {
    let s = config["stream"].as_str().ok_or("`stream` is required: `in:N` (an input) or `out:N` (an output)")?;
    Published::parse(s).ok_or_else(|| format!("`stream` must be `in:N` or `out:N`, not `{s}`"))
}

impl MxlPublish {
    /// Config: `{"stream": "in:N" | "out:N"}`.
    pub fn check(config: &Value) -> Result<(), String> {
        stream_arg(config).map(|_| ())
    }

    pub fn start(module: &str, config: &Value) -> Result<MxlPublish, String> {
        let what = stream_arg(config)?;
        let mut pubs = PUBLISHERS.write();
        if let Some(other) = pubs.get(&what) {
            return Err(format!("{what} is already published by module `{}`", other.module));
        }
        let (tx, rx) = sync_channel(VIDEO_QUEUE + AUDIO_QUEUE);
        let stats = Arc::new(Mutex::new(Stats::default()));
        let w = Writer { what, stats: stats.clone(), videos: Vec::new(), audio: None };
        let thread = std::thread::Builder::new()
            .name(format!("mxl-{}{}", what.role(), what.device()))
            .spawn(move || w.run(rx))
            .map_err(|e| e.to_string())?;
        pubs.insert(what, Publisher { module: module.to_string(), tx, stats: stats.clone() });
        let flag = match what {
            Published::Input(n) => &WANTED_IN[n as usize],
            Published::Output(n) => &WANTED_OUT[n as usize],
        };
        flag.store(true, Ordering::Relaxed);
        Ok(MxlPublish { what, stats, thread: Some(thread) })
    }
}

impl Drop for MxlPublish {
    fn drop(&mut self) {
        let flag = match self.what {
            Published::Input(n) => &WANTED_IN[n as usize],
            Published::Output(n) => &WANTED_OUT[n as usize],
        };
        flag.store(false, Ordering::Relaxed);
        // The registry holds the channel's only lasting sender: once it is
        // gone (and an offer in flight is done) the writer thread ends.
        PUBLISHERS.write().remove(&self.what);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl crate::module::Module for MxlPublish {
    fn status(&self) -> Value {
        let mut v = stats_json(&self.stats.lock());
        v["stream"] = json!(self.what.to_string());
        v["domain"] = json!(STARTED.get().map(|s| s.domain.clone()));
        v["state"] = json!(if STARTED.get().is_none() { "waiting for MXL" } else { "running" });
        v
    }
}

fn send(what: Published, m: Msg, video: bool) {
    let Some(p) = PUBLISHERS.read().get(&what).cloned() else { return };
    if let Err(TrySendError::Full(_)) = p.tx.try_send(m) {
        let mut s = p.stats.lock();
        if video {
            s.dropped_video += 1;
        } else {
            s.dropped_audio += 1;
        }
    }
}

/// Wrap a sender's source so what it sends can be published (`out:N`). The
/// wrappers check a flag per frame; while published they pass a frame
/// reference (or a 5 ms audio chunk) on; the transmit thread never waits.
pub fn tee(device: u32, media: crate::tx::Media) -> crate::tx::Media {
    use crate::tx::Media;
    if device as usize >= MAX_DEVICES {
        return media;
    }
    match media {
        Media::Video(pk, src) => {
            let fmt = pk.format().clone();
            Media::Video(pk, Box::new(VideoTee { inner: src, fmt, device }))
        }
        Media::Audio(pk, src) => {
            let channels = pk.channels();
            Media::Audio(pk, Box::new(AudioTee { inner: src, channels, device, buf: Vec::new(), first: 0 }))
        }
    }
}

/// RTP time (90 kHz) now: a frame taken by the transmit thread goes out now
/// (its packets start within the frame), so it is the frame's media time.
fn rtp_now(rate: u32) -> Option<u32> {
    Some((crate::clock::tai_now_ns()? * rate as u128 / 1_000_000_000) as u32)
}

struct VideoTee {
    inner: Box<dyn crate::tx::VideoSource>,
    fmt: VideoFormat,
    device: u32,
}

impl crate::tx::VideoSource for VideoTee {
    fn next_frame(&mut self) -> Option<FrameRef> {
        let f = self.inner.next_frame()?;
        if WANTED_OUT[self.device as usize].load(Ordering::Relaxed) {
            if let Some(rtp_ts) = rtp_now(90_000) {
                send(Published::Output(self.device), Msg::Video { fmt: self.fmt.clone(), rtp_ts, frame: f.clone() }, true);
            }
        }
        Some(f)
    }
}

/// Samples per chunk handed to the writer (5 ms at 48 kHz).
const TEE_CHUNK: usize = 240;

struct AudioTee {
    inner: Box<dyn crate::tx::AudioSource>,
    channels: usize,
    device: u32,
    /// Samples collected (`MON_CHANNELS` interleaved, S32 left-justified).
    buf: Vec<i32>,
    /// Sample index (48 kHz since the TAI epoch) of `buf[0]`.
    first: u64,
}

impl crate::tx::AudioSource for AudioTee {
    fn fill(&mut self, first_sample: u64, out: &mut [u8]) {
        self.inner.fill(first_sample, out);
        if !WANTED_OUT[self.device as usize].load(Ordering::Relaxed) {
            self.buf.clear();
            return;
        }
        let ch = self.channels.max(1);
        let n = out.len() / (3 * ch);
        let have = self.buf.len() / MON_CHANNELS;
        if have > 0 && self.first + have as u64 != first_sample {
            self.buf.clear(); // not contiguous (resync): start a new chunk
        }
        if self.buf.is_empty() {
            self.first = first_sample;
            self.buf.reserve(TEE_CHUNK * MON_CHANNELS);
        }
        for s in out.chunks_exact(3 * ch).take(n) {
            for c in 0..MON_CHANNELS {
                self.buf.push(if c < ch { i32::from_be_bytes([s[c * 3], s[c * 3 + 1], s[c * 3 + 2], 0]) } else { 0 });
            }
        }
        if self.buf.len() >= TEE_CHUNK * MON_CHANNELS {
            let pcm = std::mem::take(&mut self.buf);
            let m = Msg::Audio { rtp_ts: self.first as u32, rate: 48_000, channels: ch.min(MON_CHANNELS), pcm };
            send(Published::Output(self.device), m, false);
        }
    }
}

/// Is input `device` published? (Checked per frame on the receive worker.)
#[inline]
pub fn wants(device: u32) -> bool {
    (device as usize) < MAX_DEVICES && WANTED_IN[device as usize].load(Ordering::Relaxed)
}

/// From a receive worker: an assembled frame of `device` and its RTP time.
pub fn offer_video(device: u32, fmt: &VideoFormat, rtp_ts: u32, frame: &FrameRef) {
    send(Published::Input(device), Msg::Video { fmt: fmt.clone(), rtp_ts, frame: frame.clone() }, true);
}

/// From a receive worker: one audio chunk of `device` (`MON_CHANNELS`
/// interleaved, S32 left-justified 24-bit, `channels` of them valid).
pub fn offer_audio(device: u32, rtp_ts: u32, rate: u32, channels: usize, full: &[i32]) {
    send(Published::Input(device), Msg::Audio { rtp_ts, rate, channels, pcm: full.to_vec() }, false);
}

/// For the graph: the domain and what is published (`inputs`, `outputs`).
pub fn status_json() -> Value {
    let Some(st) = STARTED.get() else { return Value::Null };
    let pubs = PUBLISHERS.read();
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    for (what, p) in pubs.iter() {
        let mut v = stats_json(&p.stats.lock());
        v["device"] = json!(what.device());
        v["module"] = json!(p.module);
        match what {
            Published::Input(_) => inputs.push(v),
            Published::Output(_) => outputs.push(v),
        }
    }
    inputs.sort_by_key(|v| v["device"].as_u64());
    outputs.sort_by_key(|v| v["device"].as_u64());
    json!({ "domain": st.domain, "inputs": inputs, "outputs": outputs })
}

fn stats_json(s: &Stats) -> Value {
    json!({
        "video_flow": s.video_flow,
        "audio_flow": s.audio_flow,
        "video_format": s.video_format,
        "grains": s.grains,
        "grains_repeated_index": s.grains_repeated_index,
        "samples": s.samples,
        "dropped_video": s.dropped_video,
        "dropped_audio": s.dropped_audio,
        "untimed": s.untimed,
        "errors": s.errors,
        "last_error": s.last_error,
    })
}

struct VideoFlow {
    id: uuid::Uuid,
    fmt: VideoFormat,
    writer: mxl::GrainWriter,
    rate: mxl::Rational,
    last_index: Option<u64>,
}

struct AudioFlow {
    rate: u32,
    channels: usize,
    writer: mxl::SamplesWriter,
    /// Index just after the last sample written.
    next: Option<u64>,
}

struct Writer {
    what: Published,
    stats: Arc<Mutex<Stats>>,
    /// One flow per video format, the one in use first. A format change
    /// switches flows instead of replacing one: a flow keeps its format for
    /// life, and readers of the old one (a fabric initiator, another host)
    /// see it pause and carry on when the format comes back.
    videos: Vec<VideoFlow>,
    audio: Option<AudioFlow>,
}

/// Video flows kept open per published stream (formats used lately).
const MAX_VIDEO_FLOWS: usize = 4;

/// Short name of a raster (`1080p50`, `1080i50`, `720p5994`): it keys the
/// flow id, so each format has its own flow.
fn raster_name(fmt: &VideoFormat) -> String {
    roc_nmos::senders::VideoMode { width: fmt.width, height: fmt.height, rate_num: fmt.rate_num, rate_den: fmt.rate_den, interlaced: fmt.interlaced }
        .name()
}

impl Writer {
    fn run(mut self, rx: Receiver<Msg>) {
        crate::recorder::run_off_reserved_cpus();
        for m in rx {
            let Some(st) = STARTED.get() else {
                let mut s = self.stats.lock();
                s.errors += 1;
                s.last_error = Some("MXL is not running (st2110.mxl in the config)".into());
                continue;
            };
            let r = match m {
                Msg::Video { fmt, rtp_ts, frame } => self.video(st, fmt, rtp_ts, &frame),
                Msg::Audio { rtp_ts, rate, channels, pcm } => self.audio(st, rtp_ts, rate, channels, &pcm),
            };
            if let Err(e) = r {
                let mut s = self.stats.lock();
                s.errors += 1;
                let e = e.to_string();
                if s.last_error.as_deref() != Some(e.as_str()) {
                    tracing::warn!(stream = %self.what, error = %e, "MXL write failed");
                    s.last_error = Some(e);
                }
            }
        }
    }

    fn id(&self, st: &Started, what: &str) -> uuid::Uuid {
        let ns = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, b"urn:x-roc:roc-media-engine:mxl");
        uuid::Uuid::new_v5(&ns, format!("{}/{}/{}/{what}", st.seed, self.what.role(), self.what.device()).as_bytes())
    }

    fn label(&self, st: &Started) -> String {
        format!("{} {} {}", st.label_prefix, self.what.role().to_ascii_uppercase(), self.what.device())
    }

    /// Capture time (TAI ns) of RTP timestamp `rtp_ts`: the latest time the
    /// sender's media clock read `rtp_ts`, or `None` if the source is not
    /// PTP-aligned.
    fn capture_tai(rtp_ts: u32, rate: u32) -> Option<u128> {
        let age = crate::clock::media_age_ns(rtp_ts, rate)?;
        let now = crate::clock::tai_now_ns()?;
        Some((now as i128 - age as i128).max(0) as u128)
    }

    fn video(&mut self, st: &Started, fmt: VideoFormat, rtp_ts: u32, frame: &FrameRef) -> anyhow::Result<()> {
        // v210 is 10-bit whatever the source depth: one flow per raster.
        let same = |v: &VideoFlow| raster_name(&v.fmt) == raster_name(&fmt);
        if !self.videos.first().is_some_and(same) {
            let v = match self.videos.iter().position(same) {
                Some(i) => self.videos.remove(i),
                None => {
                    self.videos.truncate(MAX_VIDEO_FLOWS - 1);
                    self.open_video(st, &fmt)?
                }
            };
            tracing::info!(stream = %self.what, flow = %v.id, format = %fmt.describe(), "MXL video flow in use");
            let mut s = self.stats.lock();
            s.video_flow = Some(v.id.to_string());
            s.video_format = Some(fmt.describe());
            drop(s);
            self.videos.insert(0, v);
        }
        let v = &mut self.videos[0];
        v.fmt = fmt;
        // MXL carries interlaced video as fields (grain rate doubled): a
        // frame is two grains, top field first, starting on an even index.
        let fields = if v.fmt.interlaced { 2 } else { 1 };
        let first = match Self::capture_tai(rtp_ts, 90_000) {
            Some(t) => frame_index(t, v.fmt.rate_num, v.fmt.rate_den) * fields,
            None => {
                self.stats.lock().untimed += 1;
                let i = st.instance.get_current_index(&v.rate);
                i - i % fields
            }
        };
        if v.last_index.is_some_and(|l| first <= l) {
            self.stats.lock().grains_repeated_index += 1;
            return Ok(());
        }
        let src = (**frame).as_ref();
        for k in 0..fields {
            let mut g = v.writer.open_grain(first + k)?;
            let slices = g.total_slices();
            if fields == 2 {
                to_v210_field(&v.fmt, src, g.payload_mut(), k as usize);
            } else {
                to_v210(&v.fmt, src, g.payload_mut());
            }
            g.commit(slices)?;
        }
        v.last_index = Some(first + fields - 1);
        self.stats.lock().grains += fields;
        Ok(())
    }

    fn open_video(&self, st: &Started, fmt: &VideoFormat) -> anyhow::Result<VideoFlow> {
        let raster = raster_name(fmt);
        let id = self.id(st, &format!("video/{raster}"));
        let base = self.label(st);
        let label = format!("{base} {raster}");
        let (cw, ch) = (fmt.width / 2, fmt.height);
        let def = json!({
            "id": id.to_string(),
            "description": format!("{label} video"),
            "label": format!("{label} video"),
            "format": "urn:x-nmos:format:video",
            "media_type": "video/v210",
            "tags": { "urn:x-nmos:tag:grouphint/v1.0": [format!("{base}:Video")] },
            "parents": [],
            "grain_rate": { "numerator": fmt.rate_num, "denominator": fmt.rate_den },
            "frame_width": fmt.width,
            "frame_height": fmt.height,
            "interlace_mode": if fmt.interlaced { "interlaced_tff" } else { "progressive" },
            "colorspace": match fmt.colorimetry.as_str() { "BT2020" => "BT2020", "BT601" => "BT601", _ => "BT709" },
            "transfer_characteristic": if fmt.tcs.is_empty() { "SDR" } else { fmt.tcs.as_str() },
            "components": [
                { "name": "Y", "width": fmt.width, "height": fmt.height, "bit_depth": 10 },
                { "name": "Cb", "width": cw, "height": ch, "bit_depth": 10 },
                { "name": "Cr", "width": cw, "height": ch, "bit_depth": 10 },
            ],
        });
        let (w, _info, created) = st.instance.create_flow_writer(&def.to_string(), None)?;
        let writer = w.to_grain_writer()?;
        tracing::info!(stream = %self.what, flow = %id, format = %fmt.describe(), created, "MXL video flow open");
        Ok(VideoFlow {
            id,
            fmt: fmt.clone(),
            writer,
            // The grain rate: fields per second for interlaced flows.
            rate: mxl::Rational { numerator: (fmt.rate_num * if fmt.interlaced { 2 } else { 1 }) as _, denominator: fmt.rate_den as _ },
            last_index: None,
        })
    }

    fn audio(&mut self, st: &Started, rtp_ts: u32, rate: u32, channels: usize, pcm: &[i32]) -> anyhow::Result<()> {
        let channels = channels.clamp(1, MON_CHANNELS);
        if self.audio.as_ref().is_none_or(|a| a.rate != rate || a.channels != channels) {
            self.audio = None;
            self.audio = Some(self.open_audio(st, rate, channels)?);
        }
        let a = self.audio.as_mut().expect("opened above");
        let count = pcm.len() / MON_CHANNELS;
        if count == 0 {
            return Ok(());
        }
        let start = match Self::capture_tai(rtp_ts, rate) {
            Some(t) => (t * rate as u128 / 1_000_000_000) as u64,
            None => {
                self.stats.lock().untimed += 1;
                a.next.unwrap_or_else(|| st.instance.get_current_index(&mxl::Rational { numerator: rate as _, denominator: 1 }))
            }
        };
        // Keep the flow contiguous: chunks arrive in order, 240 samples apart.
        // Follow the computed position unless it is within one chunk of where
        // the last chunk ended (RTP jitter in the unrolled time).
        let start = match a.next {
            Some(n) if start.abs_diff(n) < count as u64 => n,
            _ => start,
        };
        let end = start + count as u64;
        let mut w = a.writer.open_samples(end, count)?;
        for ch in 0..channels.min(w.channels()) {
            let (d1, d2) = w.channel_data_mut(ch)?;
            let mut i = 0;
            for d in [d1, d2] {
                for s in d.chunks_exact_mut(4) {
                    let v = pcm[i * MON_CHANNELS + ch] as f32 / 2_147_483_648.0;
                    s.copy_from_slice(&v.to_ne_bytes());
                    i += 1;
                }
            }
        }
        w.commit()?;
        a.next = Some(end);
        self.stats.lock().samples += count as u64;
        Ok(())
    }

    fn open_audio(&self, st: &Started, rate: u32, channels: usize) -> anyhow::Result<AudioFlow> {
        let id = self.id(st, "audio");
        let label = self.label(st);
        let def = json!({
            "id": id.to_string(),
            "description": format!("{label} audio"),
            "label": format!("{label} audio"),
            "format": "urn:x-nmos:format:audio",
            "media_type": "audio/float32",
            "tags": { "urn:x-nmos:tag:grouphint/v1.0": [format!("{label}:Audio")] },
            "parents": [],
            "sample_rate": { "numerator": rate },
            "channel_count": channels,
            "bit_depth": 32,
        });
        let (w, _info, created) = st.instance.create_flow_writer(&def.to_string(), None)?;
        let writer = w.to_samples_writer()?;
        tracing::info!(stream = %self.what, flow = %id, rate, channels, created, "MXL audio flow open");
        self.stats.lock().audio_flow = Some(id.to_string());
        Ok(AudioFlow { rate, channels, writer, next: None })
    }
}

/// Index of the frame captured at TAI `t` (ns) at `num/den` frames per
/// second (frames since the epoch, rounded to the nearest).
fn frame_index(t: u128, num: u32, den: u32) -> u64 {
    let period = den as u128 * 1_000_000_000;
    ((t * num as u128 + period / 2) / period) as u64
}

/// One frame of 2110-20 4:2:2 (UYVP 10-bit or UYVY 8-bit rows, GStreamer
/// stride) into v210 rows filling `dst` (row stride = `dst.len() / height`).
///
/// Both are the same component sequence Cb Y Cr Y …; v210 packs three
/// 10-bit components into each little-endian 32-bit word, rows padded to
/// 128 bytes.
pub fn to_v210(fmt: &VideoFormat, src: &[u8], dst: &mut [u8]) {
    to_v210_rows(fmt, src, dst, None);
}

/// One field of an interlaced frame into a v210 field grain: `parity` 0 =
/// the even lines (the top field), 1 = the odd lines. MXL carries
/// interlaced video as fields, top first for `interlaced_tff`.
pub fn to_v210_field(fmt: &VideoFormat, src: &[u8], dst: &mut [u8], parity: usize) {
    to_v210_rows(fmt, src, dst, Some(parity));
}

/// The frame's rows: all, or every other one from `parity`.
fn field_rows(h: usize, parity: Option<usize>) -> (usize, impl Iterator<Item = usize>) {
    let (first, step) = match parity {
        Some(p) => (p.min(1), 2),
        None => (0, 1),
    };
    ((h.saturating_sub(first)).div_ceil(step), (first..h).step_by(step))
}

fn to_v210_rows(fmt: &VideoFormat, src: &[u8], dst: &mut [u8], parity: Option<usize>) {
    let (n, rows) = field_rows(fmt.height as usize, parity);
    if n == 0 || dst.len() < n {
        return;
    }
    let dst_stride = dst.len() / n;
    let src_stride = fmt.stride();
    let comps = fmt.width as usize * 2;
    for (i, y) in rows.enumerate() {
        let s = src.get(y * src_stride..src.len().min((y + 1) * src_stride)).unwrap_or(&[]);
        let d = &mut dst[i * dst_stride..(i + 1) * dst_stride];
        if fmt.depth == 8 {
            row_8(s, d, comps);
        } else {
            row_10(s, d, comps);
        }
    }
}

/// v210 rows (`src`, row stride = `src.len() / height`) into one frame of
/// 2110-20 4:2:2 at the format's stride: UYVP 10-bit, or UYVY 8-bit (the
/// components' top 8 bits). The inverse of [`to_v210`].
pub fn from_v210(fmt: &VideoFormat, src: &[u8], dst: &mut [u8]) {
    from_v210_rows(fmt, src, dst, None);
}

/// A v210 field grain into its lines of the frame (`parity` as in
/// [`to_v210_field`]); the other field's lines are left as they are.
pub fn from_v210_field(fmt: &VideoFormat, src: &[u8], dst: &mut [u8], parity: usize) {
    from_v210_rows(fmt, src, dst, Some(parity));
}

fn from_v210_rows(fmt: &VideoFormat, src: &[u8], dst: &mut [u8], parity: Option<usize>) {
    let (n, rows) = field_rows(fmt.height as usize, parity);
    if n == 0 || src.len() < n {
        return;
    }
    let src_stride = src.len() / n;
    let dst_stride = fmt.stride();
    let comps = fmt.width as usize * 2;
    for (i, y) in rows.enumerate() {
        let s = &src[i * src_stride..(i + 1) * src_stride];
        let Some(d) = dst.get_mut(y * dst_stride..(y + 1) * dst_stride) else { break };
        let mut c = s
            .chunks_exact(4)
            .flat_map(|w| {
                let w = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
                [w & 0x3ff, (w >> 10) & 0x3ff, (w >> 20) & 0x3ff]
            })
            .take(comps);
        if fmt.depth == 8 {
            for (o, v) in d.iter_mut().zip(c) {
                *o = (v >> 2) as u8;
            }
            continue;
        }
        for g in d.chunks_exact_mut(5) {
            let mut q = [0u64; 4];
            let mut n = 0;
            for v in q.iter_mut() {
                match c.next() {
                    Some(x) => {
                        *v = x as u64;
                        n += 1;
                    }
                    None => break,
                }
            }
            if n == 0 {
                break;
            }
            let v = q[0] << 30 | q[1] << 20 | q[2] << 10 | q[3];
            g.copy_from_slice(&v.to_be_bytes()[3..]);
        }
    }
}

/// UYVP row → v210 row. 3 pgroups (15 bytes, 12 components) → 4 words.
fn row_10(s: &[u8], d: &mut [u8], comps: usize) {
    let mut words = d.chunks_exact_mut(4);
    let mut put = |w: u32| {
        if let Some(o) = words.next() {
            o.copy_from_slice(&w.to_le_bytes());
        }
    };
    let blocks = comps / 12;
    let mut c = [0u32; 12];
    for b in 0..blocks {
        let p = &s.get(b * 15..b * 15 + 15).unwrap_or(&[0; 15]);
        for g in 0..3 {
            let q = &p[g * 5..g * 5 + 5];
            let v = (q[0] as u64) << 32 | (q[1] as u64) << 24 | (q[2] as u64) << 16 | (q[3] as u64) << 8 | q[4] as u64;
            c[g * 4] = (v >> 30) as u32 & 0x3ff;
            c[g * 4 + 1] = (v >> 20) as u32 & 0x3ff;
            c[g * 4 + 2] = (v >> 10) as u32 & 0x3ff;
            c[g * 4 + 3] = v as u32 & 0x3ff;
        }
        for k in 0..4 {
            put(c[k * 3] | c[k * 3 + 1] << 10 | c[k * 3 + 2] << 20);
        }
    }
    // Tail (width not a multiple of 6): remaining pgroups, zero padded.
    let done = blocks * 12;
    if done < comps {
        let mut rest = Vec::with_capacity(12);
        let mut g = blocks * 3;
        while rest.len() < comps - done {
            let q = s.get(g * 5..g * 5 + 5).unwrap_or(&[0; 5]);
            let v = (q[0] as u64) << 32 | (q[1] as u64) << 24 | (q[2] as u64) << 16 | (q[3] as u64) << 8 | q[4] as u64;
            rest.extend([(v >> 30) as u32 & 0x3ff, (v >> 20) as u32 & 0x3ff, (v >> 10) as u32 & 0x3ff, v as u32 & 0x3ff]);
            g += 1;
        }
        rest.resize(rest.len().div_ceil(3) * 3, 0);
        for t in rest.chunks_exact(3) {
            put(t[0] | t[1] << 10 | t[2] << 20);
        }
    }
}

/// UYVY 8-bit row → v210 row (components scaled to 10 bit).
fn row_8(s: &[u8], d: &mut [u8], comps: usize) {
    let mut words = d.chunks_exact_mut(4);
    let comp = |i: usize| (s.get(i).copied().unwrap_or(0) as u32) << 2;
    let mut i = 0;
    while i < comps {
        let w = comp(i) | if i + 1 < comps { comp(i + 1) << 10 } else { 0 } | if i + 2 < comps { comp(i + 2) << 20 } else { 0 };
        if let Some(o) = words.next() {
            o.copy_from_slice(&w.to_le_bytes());
        }
        i += 3;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(width: u32, depth: u8) -> VideoFormat {
        VideoFormat {
            width,
            height: 1,
            rate_num: 50,
            rate_den: 1,
            interlaced: false,
            depth,
            colorimetry: "BT709".into(),
            tcs: "SDR".into(),
        }
    }

    /// Pack 10-bit components (Cb Y Cr Y …) as 2110-20 UYVP bytes.
    fn uyvp(c: &[u32]) -> Vec<u8> {
        let mut out = Vec::new();
        for g in c.chunks(4) {
            let v = (g[0] as u64) << 30 | (g[1] as u64) << 20 | (g[2] as u64) << 10 | g[3] as u64;
            out.extend_from_slice(&v.to_be_bytes()[3..]);
        }
        out
    }

    fn v210_comps(d: &[u8], n: usize) -> Vec<u32> {
        d.chunks_exact(4)
            .flat_map(|w| {
                let w = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
                [w & 0x3ff, (w >> 10) & 0x3ff, (w >> 20) & 0x3ff]
            })
            .take(n)
            .collect()
    }

    #[test]
    fn ten_bit_row_keeps_component_order() {
        let f = fmt(12, 10);
        let comps: Vec<u32> = (0..24).map(|i| 64 + i * 37).collect();
        let src = uyvp(&comps);
        let mut dst = vec![0u8; 128];
        to_v210(&f, &src, &mut dst);
        assert_eq!(v210_comps(&dst, 24), comps);
    }

    #[test]
    fn width_not_multiple_of_six_is_padded() {
        let f = fmt(8, 10);
        let comps: Vec<u32> = (0..16).map(|i| 100 + i).collect();
        let mut src = uyvp(&comps);
        src.resize(f.stride(), 0);
        let mut dst = vec![0u8; 128];
        to_v210(&f, &src, &mut dst);
        assert_eq!(v210_comps(&dst, 16), comps);
        assert_eq!(v210_comps(&dst, 18)[16..], [0, 0]);
    }

    #[test]
    fn each_raster_has_its_own_name() {
        let mut f = fmt(1920, 10);
        f.height = 1080;
        f.rate_num = 50;
        f.interlaced = false;
        assert_eq!(raster_name(&f), "1080p50");
        f.rate_num = 25;
        f.interlaced = true;
        assert_eq!(raster_name(&f), "1080i50");
        f.depth = 8;
        assert_eq!(raster_name(&f), "1080i50"); // v210 either way: same flow
    }

    #[test]
    fn publish_streams_parse() {
        assert_eq!(Published::parse("in:3"), Some(Published::Input(3)));
        assert_eq!(Published::parse(" out: 1 "), Some(Published::Output(1)));
        assert_eq!(Published::parse("module:x"), None);
        assert_eq!(Published::parse("in:9999"), None);
        assert_eq!(Published::Input(2).to_string(), "in:2");
        assert!(MxlPublish::check(&json!({ "stream": "out:1" })).is_ok());
        assert!(MxlPublish::check(&json!({})).is_err());
    }

    #[test]
    fn from_v210_inverts_to_v210() {
        for (w, depth) in [(12, 10), (8, 10), (1920, 10), (6, 8)] {
            let mut f = fmt(w, depth);
            f.height = 2;
            let src: Vec<u8> = (0..f.frame_bytes()).map(|i| (i * 7 + 3) as u8).collect();
            let row = (w as usize).div_ceil(48) * 128;
            let mut v210 = vec![0u8; row * 2];
            to_v210(&f, &src, &mut v210);
            let mut back = vec![0u8; f.frame_bytes()];
            from_v210(&f, &v210, &mut back);
            let used = if depth == 8 { w as usize * 2 } else { w as usize / 2 * 5 };
            for y in 0..2 {
                let r = y * f.stride();
                assert_eq!(back[r..r + used], src[r..r + used], "width {w} depth {depth} row {y}");
            }
        }
    }

    #[test]
    fn fields_split_and_weave_back() {
        let mut f = fmt(12, 10);
        f.height = 6;
        f.rate_num = 25;
        f.interlaced = true;
        let src: Vec<u8> = (0..f.frame_bytes()).map(|i| (i * 13 + 5) as u8).collect();
        let used = 12 / 2 * 5;
        let mut back = vec![0u8; f.frame_bytes()];
        for parity in 0..2 {
            // A field grain holds half the lines, top (even) field first.
            let mut field = vec![0u8; 128 * 3];
            to_v210_field(&f, &src, &mut field, parity);
            let mut line = vec![0u8; 128];
            let mut one = f.clone();
            one.height = 1;
            for i in 0..3 {
                let y = parity + 2 * i;
                to_v210(&one, &src[y * f.stride()..(y + 1) * f.stride()], &mut line);
                assert_eq!(field[i * 128..(i + 1) * 128], line[..], "field {parity} line {i} is frame line {y}");
            }
            from_v210_field(&f, &field, &mut back, parity);
        }
        for y in 0..6 {
            let r = y * f.stride();
            assert_eq!(back[r..r + used], src[r..r + used], "row {y}");
        }
    }

    #[test]
    fn frame_index_rounds_to_nearest() {
        assert_eq!(frame_index(0, 25, 1), 0);
        assert_eq!(frame_index(39_000_000, 25, 1), 1);
        assert_eq!(frame_index(41_000_000, 25, 1), 1);
        assert_eq!(frame_index(1_000_000_000, 30000, 1001), 30);
    }

    #[test]
    fn eight_bit_is_scaled() {
        let f = fmt(6, 8);
        let src: Vec<u8> = (0..12).map(|i| 16 + i as u8).collect();
        let mut dst = vec![0u8; 128];
        to_v210(&f, &src, &mut dst);
        let want: Vec<u32> = src.iter().map(|&b| (b as u32) << 2).collect();
        assert_eq!(v210_comps(&dst, 12), want);
    }
}
