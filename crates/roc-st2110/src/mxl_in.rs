//! MXL input: the `mxl-source` module, which reads an MXL video flow and/or
//! audio flow from the shared-memory domain and publishes it on the media bus
//! (so a sender can play it out), and the flow browser (every flow in the
//! domain, ours or another program's).
//!
//! Both follow the writer: video `video/v210` grains are read as they are
//! committed and converted to 2110-20 wire format in a recycled buffer; audio
//! `audio/float32` is read in 5 ms chunks as the flow's head passes them and
//! put on the bus as S32LE (the sender's audio ring absorbs a writer that
//! commits in bigger batches). Writers differ in how far behind "now" they
//! commit (this engine ~5 ms, GStreamer's ~35 ms), so no fixed read delay fits
//! all. Each runs on its own thread, off the reserved CPUs; a flow that does
//! not exist yet (or went away) is retried every second.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::format::VideoFormat;
use crate::tap::StreamId;

/// Audio chunk read and published at a time (5 ms).
const AUDIO_CHUNK: usize = 240;
const BUS_CHANNELS: usize = 8;
const RETRY: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Stats {
    state: String,
    video_format: Option<String>,
    video_label: Option<String>,
    audio_label: Option<String>,
    audio_channels: Option<usize>,
    grains: u64,
    /// Grains not committed in time (the sender repeats a frame).
    grains_missed: u64,
    /// Fell behind the writer: jumped to its head.
    video_resyncs: u64,
    audio_chunks: u64,
    /// Half-second spells with no new audio (the writer stopped or stalled).
    audio_missed: u64,
    audio_resyncs: u64,
    errors: u64,
    last_error: Option<String>,
}

pub struct MxlSource {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    stats: Arc<Mutex<Stats>>,
    video: Option<String>,
    audio: Option<String>,
}

fn flow_arg(config: &Value, key: &str) -> Result<Option<String>, String> {
    match &config[key] {
        Value::Null => Ok(None),
        Value::String(s) if s.trim().is_empty() => Ok(None),
        Value::String(s) => uuid::Uuid::parse_str(s.trim())
            .map(|u| Some(u.to_string()))
            .map_err(|_| format!("`{key}` is not a flow id: `{s}`")),
        _ => Err(format!("`{key}` must be a flow id")),
    }
}

impl MxlSource {
    /// Config: `{"video": FLOW_ID?, "audio": FLOW_ID?}`, at least one.
    pub fn check(config: &Value) -> Result<(), String> {
        let (v, a) = (flow_arg(config, "video")?, flow_arg(config, "audio")?);
        if v.is_none() && a.is_none() {
            return Err("give a video flow, an audio flow or both".into());
        }
        Ok(())
    }

    pub fn start(stream: StreamId, config: &Value) -> Result<MxlSource, String> {
        Self::check(config)?;
        let video = flow_arg(config, "video")?;
        let audio = flow_arg(config, "audio")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(Stats { state: "starting".into(), ..Default::default() }));
        let mut threads = Vec::new();
        let name = match &stream {
            StreamId::Module(id) => id.clone(),
            StreamId::Input(n) => n.to_string(),
        };
        if let Some(id) = video.clone() {
            let (stop, stats, stream) = (stop.clone(), stats.clone(), stream.clone());
            threads.push(
                std::thread::Builder::new()
                    .name(format!("mxl-src-v-{name}"))
                    .spawn(move || run(&stop, &stats, "video", |inst| read_video(inst, &id, &stream, &stop, &stats)))
                    .map_err(|e| e.to_string())?,
            );
        }
        if let Some(id) = audio.clone() {
            let (stop, stats, stream) = (stop.clone(), stats.clone(), stream.clone());
            threads.push(
                std::thread::Builder::new()
                    .name(format!("mxl-src-a-{name}"))
                    .spawn(move || run(&stop, &stats, "audio", |inst| read_audio(inst, &id, &stream, &stop, &stats)))
                    .map_err(|e| e.to_string())?,
            );
        }
        Ok(MxlSource { stop, threads, stats, video, audio })
    }
}

impl Drop for MxlSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl crate::module::Module for MxlSource {
    fn status(&self) -> Value {
        let s = self.stats.lock();
        json!({
            "state": s.state,
            "video_flow": self.video,
            "audio_flow": self.audio,
            "video_label": s.video_label,
            "audio_label": s.audio_label,
            "video_format": s.video_format,
            "audio_channels": s.audio_channels,
            "grains": s.grains,
            "grains_missed": s.grains_missed,
            "video_resyncs": s.video_resyncs,
            "audio_chunks": s.audio_chunks,
            "audio_missed": s.audio_missed,
            "audio_resyncs": s.audio_resyncs,
            "errors": s.errors,
            "last_error": s.last_error,
        })
    }
}

/// Run `body` until stopped: it returns on a lost flow or an error, which is
/// recorded, and is started again after [`RETRY`].
fn run(
    stop: &AtomicBool,
    stats: &Mutex<Stats>,
    what: &'static str,
    mut body: impl FnMut(&mxl::MxlInstance) -> Result<(), String>,
) {
    crate::recorder::run_off_reserved_cpus();
    while !stop.load(Ordering::Relaxed) {
        let r = match crate::mxl_out::instance() {
            Some((inst, _)) => body(&inst),
            None => Err("MXL is not running (st2110.mxl in the config)".into()),
        };
        if let Err(e) = r {
            let mut s = stats.lock();
            s.errors += 1;
            s.state = format!("{what}: waiting");
            if s.last_error.as_deref() != Some(e.as_str()) {
                tracing::warn!(what, error = %e, "MXL source");
                s.last_error = Some(e);
            }
        }
        let mut waited = Duration::ZERO;
        while waited < RETRY && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
            waited += Duration::from_millis(50);
        }
    }
}

fn flow_def(inst: &mxl::MxlInstance, id: &str) -> Result<Value, String> {
    let def = inst.get_flow_def(id).map_err(|e| format!("flow {id}: {e}"))?;
    serde_json::from_str(&def).map_err(|e| format!("flow {id}: bad definition: {e}"))
}

fn rate(v: &Value) -> Option<(u32, u32)> {
    let n = v["numerator"].as_u64()? as u32;
    let d = v["denominator"].as_u64().unwrap_or(1) as u32;
    (n > 0 && d > 0).then_some((n, d))
}

/// The video format of a `video/v210` flow definition (10-bit 4:2:2).
fn video_format(def: &Value) -> Result<VideoFormat, String> {
    if def["media_type"] != "video/v210" {
        return Err(format!("flow is {}, not video/v210", def["media_type"]));
    }
    let (rate_num, rate_den) = rate(&def["grain_rate"]).ok_or("flow has no grain_rate")?;
    let width = def["frame_width"].as_u64().ok_or("flow has no frame_width")? as u32;
    let height = def["frame_height"].as_u64().ok_or("flow has no frame_height")? as u32;
    Ok(VideoFormat {
        width,
        height,
        rate_num,
        rate_den,
        interlaced: def["interlace_mode"].as_str().is_some_and(|m| m.starts_with("interlaced")),
        depth: 10,
        colorimetry: def["colorspace"].as_str().unwrap_or("BT709").to_string(),
        tcs: def["transfer_characteristic"].as_str().unwrap_or("SDR").to_string(),
    })
}

fn read_video(
    inst: &mxl::MxlInstance,
    id: &str,
    stream: &StreamId,
    stop: &AtomicBool,
    stats: &Mutex<Stats>,
) -> Result<(), String> {
    let def = flow_def(inst, id)?;
    let fmt = video_format(&def)?;
    let reader = inst
        .create_flow_reader(id)
        .and_then(|r| r.to_grain_reader())
        .map_err(|e| format!("flow {id}: {e}"))?;
    // Interlaced flows carry fields: two grains per frame, top field first
    // on an even index (the grain rate is twice the frame rate).
    let fields: u64 = if fmt.interlaced { 2 } else { 1 };
    let period = Duration::from_nanos(1_000_000_000 * fmt.rate_den as u64 / (fmt.rate_num as u64 * fields));
    let pool = crate::pool::FramePool::new(fmt.frame_bytes());
    pool.prefill(4);
    {
        let mut s = stats.lock();
        s.video_format = Some(fmt.describe());
        s.video_label = def["label"].as_str().map(String::from);
        s.state = "running".into();
        s.last_error = None;
    }
    tracing::info!(flow = %id, format = %fmt.describe(), stream = %stream, "MXL source: reading video");
    // The latest grain, or for fields the first field of the latest frame.
    let head = |r: &mxl::GrainReader| {
        r.get_runtime_info().map(|i| i.headIndex - i.headIndex % fields).map_err(|e| format!("flow {id}: {e}"))
    };
    let mut next = head(&reader)?;
    // The frame whose top field is in (interlaced).
    let mut woven = None;
    while !stop.load(Ordering::Relaxed) {
        match reader.get_complete_grain(next, period * 2) {
            Ok(g) if g.index == next => {
                if fields == 1 {
                    let mut buf = pool.get();
                    crate::mxl_out::from_v210(&fmt, g.payload, buf.as_mut());
                    crate::tap::publish_video(stream, &fmt, Arc::new(buf));
                    stats.lock().grains += 1;
                } else if next % 2 == 0 {
                    let mut buf = pool.get();
                    crate::mxl_out::from_v210_field(&fmt, g.payload, buf.as_mut(), 0);
                    woven = Some(buf);
                } else if let Some(mut buf) = woven.take() {
                    crate::mxl_out::from_v210_field(&fmt, g.payload, buf.as_mut(), 1);
                    crate::tap::publish_video(stream, &fmt, Arc::new(buf));
                    stats.lock().grains += 1;
                }
                next += 1;
            }
            // An older grain still in the slot: ours is not written yet.
            Ok(g) if g.index < next => std::thread::sleep(period / 4),
            // A newer one: ours was overwritten (we are behind).
            Ok(_) | Err(mxl::Error::OutOfRangeTooLate) => {
                stats.lock().video_resyncs += 1;
                woven = None;
                next = head(&reader)?;
            }
            Err(mxl::Error::Timeout) | Err(mxl::Error::OutOfRangeTooEarly) => {
                // Not committed in time: skip it if the writer has moved on,
                // else keep waiting (a writer that stopped is waited for).
                let h = head(&reader)?;
                if h > next {
                    stats.lock().grains_missed += 1;
                    // Skip to the next frame (a half-woven one is dropped).
                    woven = None;
                    next = if h - next > 4 * fields { h } else { next + fields - next % fields };
                }
                if !crate::mxl_out::flow_exists(inst, id) {
                    return Err(format!("flow {id} went away"));
                }
            }
            Err(e) => return Err(format!("flow {id}: {e}")),
        }
    }
    Ok(())
}

fn read_audio(
    inst: &mxl::MxlInstance,
    id: &str,
    stream: &StreamId,
    stop: &AtomicBool,
    stats: &Mutex<Stats>,
) -> Result<(), String> {
    let def = flow_def(inst, id)?;
    if def["media_type"] != "audio/float32" {
        return Err(format!("flow is {}, not audio/float32", def["media_type"]));
    }
    if rate(&def["sample_rate"]) != Some((48_000, 1)) {
        return Err("only 48 kHz audio flows can be read".into());
    }
    let channels = def["channel_count"].as_u64().unwrap_or(0) as usize;
    let reader = inst
        .create_flow_reader(id)
        .and_then(|r| r.to_samples_reader())
        .map_err(|e| format!("flow {id}: {e}"))?;
    {
        let mut s = stats.lock();
        s.audio_channels = Some(channels);
        s.audio_label = def["label"].as_str().map(String::from);
        s.state = "running".into();
        s.last_error = None;
    }
    tracing::info!(flow = %id, channels, stream = %stream, "MXL source: reading audio");
    let mut chunk = vec![0u8; AUDIO_CHUNK * BUS_CHANNELS * 4];
    // Index just after the last chunk read.
    let mut end: Option<u64> = None;
    // How long the head has not passed the next chunk.
    let mut stalled = Duration::ZERO;
    const POLL: Duration = Duration::from_millis(2);
    while !stop.load(Ordering::Relaxed) {
        let head = reader.get_runtime_info().map(|i| i.headIndex).map_err(|e| format!("flow {id}: {e}"))?;
        let want = match end {
            // In step with the writer (within a second either way).
            Some(e) if e <= head + 48_000 && head.saturating_sub(e) <= 48_000 => e + AUDIO_CHUNK as u64,
            Some(_) => {
                stats.lock().audio_resyncs += 1;
                head
            }
            None => head,
        };
        if want > head {
            // Not written yet. A writer that stopped: the sender's ring runs
            // dry and plays silence; check now and then that the flow is there.
            std::thread::sleep(POLL);
            stalled += POLL;
            if stalled >= Duration::from_millis(500) {
                stats.lock().audio_missed += 1;
                stalled = Duration::ZERO;
                if !crate::mxl_out::flow_exists(inst, id) {
                    return Err(format!("flow {id} went away"));
                }
            }
            continue;
        }
        stalled = Duration::ZERO;
        chunk.fill(0);
        match reader.get_samples_non_blocking(want, AUDIO_CHUNK) {
            Ok(d) => {
                for ch in 0..d.num_of_channels().min(BUS_CHANNELS) {
                    let (a, b) = d.channel_data(ch).map_err(|e| format!("flow {id}: {e}"))?;
                    for (k, s) in a.chunks_exact(4).chain(b.chunks_exact(4)).take(AUDIO_CHUNK).enumerate() {
                        let v = f32::from_ne_bytes([s[0], s[1], s[2], s[3]]);
                        let i = (v.clamp(-1.0, 1.0) as f64 * 2_147_483_647.0) as i32;
                        let o = (k * BUS_CHANNELS + ch) * 4;
                        chunk[o..o + 4].copy_from_slice(&i.to_le_bytes());
                    }
                }
                stats.lock().audio_chunks += 1;
            }
            Err(mxl::Error::OutOfRangeTooLate) => {
                stats.lock().audio_resyncs += 1;
                end = None;
                continue;
            }
            Err(mxl::Error::OutOfRangeTooEarly) | Err(mxl::Error::Timeout) => {
                std::thread::sleep(POLL);
                continue;
            }
            Err(e) => return Err(format!("flow {id}: {e}")),
        }
        crate::tap::publish_audio(stream, &chunk);
        end = Some(want);
    }
    Ok(())
}

/// Every flow in the domain: definition summary, whether it is being
/// written, and whether it is one of ours.
pub fn flows() -> Result<Value, String> {
    let (inst, domain) = crate::mxl_out::instance().ok_or("MXL is not running (st2110.mxl in the config)")?;
    let own = crate::mxl_out::own_flows();
    let mut out = Vec::new();
    let dir = std::fs::read_dir(domain).map_err(|e| format!("{domain}: {e}"))?;
    for entry in dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(id) = name.strip_suffix(".mxl-flow") else { continue };
        let Ok(def) = flow_def(&inst, id) else { continue };
        let runtime = inst.create_flow_reader(id).and_then(|r| r.get_info()).ok().map(|i| i.runtime);
        let head = runtime.as_ref().map(|r| r.head_index()).unwrap_or(0);
        // Being written: its head is within 2 s of "now" at its own rate (the
        // last write time is not kept for audio flows).
        let active = match rate(&def["grain_rate"]).or_else(|| rate(&def["sample_rate"])) {
            Some((n, d)) if head > 0 => {
                let now = inst.get_current_index(&mxl::Rational { numerator: n as _, denominator: d as _ });
                now.abs_diff(head) <= 2 * n as u64 / d as u64
            }
            _ => false,
        };
        let kind = match def["format"].as_str() {
            Some("urn:x-nmos:format:video") => "video",
            Some("urn:x-nmos:format:audio") => "audio",
            Some("urn:x-nmos:format:data") => "data",
            _ => "other",
        };
        let group = def["tags"]["urn:x-nmos:tag:grouphint/v1.0"][0]
            .as_str()
            .map(|g| g.rsplit_once(':').map(|(a, _)| a).unwrap_or(g).to_string());
        out.push(json!({
            "id": id,
            "label": def["label"],
            "description": def["description"],
            "kind": kind,
            "media_type": def["media_type"],
            "group": group,
            "video_format": video_format(&def).ok().map(|f| f.describe()),
            "channels": def["channel_count"],
            "sample_rate": def["sample_rate"]["numerator"],
            "active": active,
            "head_index": runtime.as_ref().map(|r| r.head_index()),
            "ours": own.iter().any(|(f, _)| f == id),
            "publisher": own.iter().find(|(f, _)| f == id).map(|(_, m)| m.clone()),
        }));
    }
    out.sort_by(|a, b| {
        (a["group"].as_str(), a["label"].as_str(), a["kind"].as_str()).cmp(&(b["group"].as_str(), b["label"].as_str(), b["kind"].as_str()))
    });
    Ok(json!({ "domain": domain, "flows": out }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_format_from_flow_definition() {
        let def = json!({
            "media_type": "video/v210",
            "grain_rate": { "numerator": 30000, "denominator": 1001 },
            "frame_width": 1920,
            "frame_height": 1080,
            "interlace_mode": "interlaced_tff",
            "colorspace": "BT709",
        });
        let f = video_format(&def).unwrap();
        assert_eq!((f.width, f.height, f.rate_num, f.rate_den, f.interlaced, f.depth), (1920, 1080, 30000, 1001, true, 10));
        assert!(video_format(&json!({ "media_type": "video/raw" })).is_err());
    }

    #[test]
    fn config_needs_a_flow_id() {
        assert!(MxlSource::check(&json!({})).is_err());
        assert!(MxlSource::check(&json!({ "video": "not-a-uuid" })).is_err());
        assert!(MxlSource::check(&json!({ "video": "70d9c65b-8d9e-5e4a-86f8-fc0a28a60648" })).is_ok());
        assert!(MxlSource::check(&json!({ "audio": "c539a2b5-1891-59a2-ba56-34a21fcc5705", "video": "" })).is_ok());
    }
}
