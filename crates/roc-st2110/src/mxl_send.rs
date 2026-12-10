//! The `mxl-send` module: sends what a publish module writes (`in:N` or
//! `out:N`, see [`crate::mxl_out`]) to another host over MXL fabrics, into
//! the domain of a `roc-mxl-receiver` there.
//!
//! One thread per medium (video, audio) runs an initiator on the flow the
//! publish module writes now. The receiver makes a matching flow and a target
//! for it on request ([`roc_mxl_fabric::proto`]). When the stream changes
//! format the publish module switches to that format's flow; the thread
//! follows it, asking the receiver for a target for the new flow (or the one
//! it kept from before), so the far side always has the stream in its own
//! format. A broken link is rebuilt, with a fresh target, after a pause.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::Mutex;
use roc_mxl_fabric::{proto, Counters, IfaceSpec, Link};
use serde_json::{json, Value};

use crate::mxl_out::Published;

pub(crate) const PROVIDERS: &[&str] = &["auto", "tcp", "verbs", "efa", "shm"];

/// (stream, receiver) pairs being sent: one link each.
static SENDING: LazyLock<Mutex<HashSet<(Published, String)>>> = LazyLock::new(Default::default);

struct Settings {
    what: Published,
    receiver: String,
    spec: IfaceSpec,
    video: bool,
    audio: bool,
}

fn settings(config: &Value) -> Result<Settings, String> {
    let s = config["stream"].as_str().ok_or("`stream` is required: `in:N` or `out:N` (published to MXL)")?;
    let what = Published::parse(s).ok_or_else(|| format!("`stream` must be `in:N` or `out:N`, not `{s}`"))?;
    let receiver = config["receiver"].as_str().map(str::trim).unwrap_or("").to_string();
    let port_ok = receiver.rsplit_once(':').is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok_and(|p| p > 0));
    if !port_ok || receiver.len() > 128 {
        return Err("`receiver` is required: the receiver's control address, `host:port`".into());
    }
    let text = |k: &str| -> Result<Option<String>, String> {
        match config[k].as_str().map(str::trim) {
            None if config[k].is_null() => Ok(None),
            Some("") => Ok(None),
            Some(t) if t.len() <= 64 && !t.contains(char::is_whitespace) => Ok(Some(t.to_string())),
            _ => Err(format!("`{k}` must be a short string without spaces")),
        }
    };
    let node = text("node")?;
    let provider = text("provider")?;
    if let Some(p) = &provider {
        if !PROVIDERS.contains(&p.as_str()) {
            return Err(format!("`provider` must be one of {}", PROVIDERS.join(", ")));
        }
    }
    let flag = |k: &str| -> Result<bool, String> {
        match &config[k] {
            Value::Null => Ok(true),
            Value::Bool(b) => Ok(*b),
            _ => Err(format!("`{k}` must be true or false")),
        }
    };
    let (video, audio) = (flag("video")?, flag("audio")?);
    if !video && !audio {
        return Err("nothing to send: `video` and `audio` are both off".into());
    }
    Ok(Settings { what, receiver, spec: IfaceSpec { node, service: None, provider }, video, audio })
}

/// One medium's sending thread, as the status shows it.
struct Lane {
    video: bool,
    state: Mutex<LaneState>,
}

#[derive(Default)]
struct LaneState {
    state: String,
    flow: Option<String>,
    counters: Arc<Counters>,
    links: u64,
    last_error: Option<String>,
}

impl Lane {
    fn set(&self, state: &str, flow: Option<&str>) {
        let mut s = self.state.lock();
        s.state = state.to_string();
        s.flow = flow.map(str::to_string);
    }

    fn error(&self, what: Published, e: &str) {
        let mut s = self.state.lock();
        if s.last_error.as_deref() != Some(e) {
            tracing::warn!(stream = %what, medium = if self.video { "video" } else { "audio" }, error = %e, "MXL send");
        }
        s.state = "error".into();
        s.last_error = Some(e.to_string());
    }

    fn json(&self) -> Value {
        let s = self.state.lock();
        let mut v = s.counters.json();
        v["state"] = json!(s.state);
        v["flow"] = json!(s.flow);
        v["links"] = json!(s.links);
        v["last_error"] = json!(s.last_error);
        v
    }
}

pub struct MxlSend {
    what: Published,
    receiver: String,
    stop: Arc<AtomicBool>,
    lanes: Vec<Arc<Lane>>,
    threads: Vec<JoinHandle<()>>,
}

impl MxlSend {
    /// Config: `{"stream": "in:N" | "out:N", "receiver": "host:port",
    /// "node": local fabric address, "provider": "tcp" | …, "video": true,
    /// "audio": true}`.
    pub fn check(config: &Value) -> Result<(), String> {
        settings(config).map(|_| ())
    }

    pub fn start(config: &Value) -> Result<MxlSend, String> {
        let s = settings(config)?;
        if !SENDING.lock().insert((s.what, s.receiver.clone())) {
            return Err(format!("{} is already sent to {}", s.what, s.receiver));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let mut m = MxlSend { what: s.what, receiver: s.receiver.clone(), stop: stop.clone(), lanes: Vec::new(), threads: Vec::new() };
        for video in [true, false].into_iter().filter(|v| if *v { s.video } else { s.audio }) {
            let lane = Arc::new(Lane { video, state: Mutex::new(LaneState { state: "starting".into(), ..Default::default() }) });
            let (l, st, receiver, spec, what) = (lane.clone(), stop.clone(), s.receiver.clone(), s.spec.clone(), s.what);
            let name = format!("mxl-send-{}{}", if video { 'v' } else { 'a' }, what.device());
            let t = std::thread::Builder::new()
                .name(name)
                .spawn(move || run(what, &receiver, &spec, &l, &st))
                .map_err(|e| e.to_string())?;
            m.lanes.push(lane);
            m.threads.push(t);
        }
        Ok(m)
    }
}

impl Drop for MxlSend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        SENDING.lock().remove(&(self.what, self.receiver.clone()));
    }
}

impl crate::module::Module for MxlSend {
    fn status(&self) -> Value {
        let mut v = json!({ "stream": self.what.to_string(), "receiver": self.receiver });
        let mut states = Vec::new();
        for l in &self.lanes {
            let j = l.json();
            states.push(j["state"].as_str().unwrap_or("").to_string());
            v[if l.video { "video" } else { "audio" }] = j;
        }
        // The module's state: the worst of its lanes.
        let state = ["error", "waiting", "connecting", "starting", "sending"]
            .into_iter()
            .find(|s| states.iter().any(|x| x.starts_with(s)))
            .unwrap_or("starting");
        v["state"] = json!(state);
        v
    }
}

/// The flow of `what` to send for this medium, if it is published.
fn wanted(what: Published, video: bool) -> Option<String> {
    let (v, a) = crate::mxl_out::current_flows(what)?;
    if video {
        v
    } else {
        a
    }
}

/// Sleep up to `d`, returning early once `stop` is set.
fn pause(stop: &AtomicBool, d: Duration) {
    let end = std::time::Instant::now() + d;
    while !stop.load(Ordering::Relaxed) && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run(what: Published, receiver: &str, spec: &IfaceSpec, lane: &Lane, stop: &AtomicBool) {
    crate::recorder::run_off_reserved_cpus();
    // Ask for a fresh target after a failure (the old one may be stuck).
    let mut renew = false;
    while !stop.load(Ordering::Relaxed) {
        let Some(flow) = wanted(what, lane.video) else {
            lane.set(&format!("waiting for {what} to be published to MXL"), None);
            pause(stop, Duration::from_millis(500));
            continue;
        };
        lane.set("connecting", Some(&flow));
        let link = (|| -> Result<Link, String> {
            let sdk = crate::mxl_out::fabric_sdk()?;
            let (_, domain) = crate::mxl_out::instance().ok_or("MXL is not running")?;
            let def = crate::mxl_out::flow_def(&flow)?;
            let info = proto::request_target(receiver, &def, renew).map_err(|e| e.to_string())?;
            Link::open(&sdk, domain, &flow, &info, spec, Duration::from_secs(5)).map_err(|e| e.to_string())
        })();
        let mut link = match link {
            Ok(l) => l,
            Err(e) => {
                lane.error(what, &e);
                renew = true;
                pause(stop, Duration::from_secs(2));
                continue;
            }
        };
        renew = false;
        let counters = Arc::new(Counters::default());
        {
            let mut s = lane.state.lock();
            s.state = "sending".into();
            s.counters = counters.clone();
            s.links += 1;
        }
        tracing::info!(stream = %what, flow = %flow, receiver, "MXL send connected");
        let r = link.run(&|| stop.load(Ordering::Relaxed) || wanted(what, lane.video).as_deref() != Some(flow.as_str()), &counters);
        drop(link);
        if let Err(e) = r {
            lane.error(what, &e.to_string());
            renew = true;
            pause(stop, Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_checked() {
        let ok = settings(&json!({ "stream": "out:1", "receiver": "192.0.2.11:5100" })).unwrap();
        assert_eq!(ok.what, Published::Output(1));
        assert!(ok.video && ok.audio);
        assert!(ok.spec.node.is_none() && ok.spec.provider.is_none());
        let full = json!({ "stream": "in:2", "receiver": "rx.example:5100", "node": "192.0.2.12", "provider": "tcp", "audio": false });
        let s = settings(&full).unwrap();
        assert_eq!(s.spec.node.as_deref(), Some("192.0.2.12"));
        assert!(s.video && !s.audio);
        for bad in [
            json!({ "receiver": "192.0.2.11:5100" }),
            json!({ "stream": "out:1" }),
            json!({ "stream": "out:1", "receiver": "192.0.2.11" }),
            json!({ "stream": "out:1", "receiver": "192.0.2.11:0" }),
            json!({ "stream": "x:1", "receiver": "192.0.2.11:5100" }),
            json!({ "stream": "out:1", "receiver": "192.0.2.11:5100", "provider": "udp" }),
            json!({ "stream": "out:1", "receiver": "192.0.2.11:5100", "video": false, "audio": false }),
            json!({ "stream": "out:1", "receiver": "192.0.2.11:5100", "node": "a b" }),
        ] {
            assert!(settings(&bad).is_err(), "{bad}");
        }
    }
}
