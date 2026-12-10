//! Takes MXL flows from senders on other hosts (the engine's `mxl-send`
//! module) into a local MXL domain over MXL fabrics.
//!
//! Senders connect to the control port and ask for a target per flow, with
//! the flow's definition; the receiver makes the flow (same id) and a target
//! on the next free fabric port, and commits what the sender writes into it.
//! A format change on the sending side is a new flow: the sender asks again
//! and both flows stay here (the old one paused). Local readers find the
//! flows by id, as on the sending host.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use clap::Parser;
use roc_mxl_fabric::{proto, Counters, IfaceSpec, Sdk, Target};
use serde_json::{json, Value};

#[derive(Parser, Debug)]
#[command(about = "Receive MXL flows from other hosts over MXL fabrics")]
struct Args {
    /// The MXL SDK library (libmxl.so).
    #[arg(long)]
    library: PathBuf,
    /// libmxl-fabrics.so (default: next to libmxl.so, or fabrics/ofi/ below it).
    #[arg(long)]
    fabrics_library: Option<PathBuf>,
    /// The MXL domain flows are written into (on tmpfs).
    #[arg(long, default_value = "/dev/shm/mxl")]
    domain: String,
    /// Control address senders connect to.
    #[arg(long, default_value = "0.0.0.0:5100")]
    listen: String,
    /// Local fabric address the targets listen on (the IP on the link to
    /// the senders). Default: the best interface found.
    #[arg(long)]
    node: Option<String>,
    /// Fabric provider: tcp, verbs, efa, shm (default: the best available).
    #[arg(long)]
    provider: Option<String>,
    /// First fabric port; each flow's target takes the next free one.
    #[arg(long, default_value_t = 5200)]
    port_base: u16,
    /// Most flows kept; past that the longest idle one is dropped.
    #[arg(long, default_value_t = 16)]
    max_flows: usize,
    /// Write the flows and their counters (JSON) to this file every second.
    #[arg(long)]
    state: Option<PathBuf>,
}

struct Flow {
    label: String,
    media_type: String,
    info: String,
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
    error: Arc<Mutex<Option<String>>>,
    since: Instant,
}

impl Flow {
    fn alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    fn json(&self, id: &str) -> Value {
        let mut v = self.counters.json();
        v["id"] = json!(id);
        v["label"] = json!(self.label);
        v["media_type"] = json!(self.media_type);
        v["port"] = json!(self.port);
        v["running"] = json!(self.alive());
        v["error"] = json!(self.error.lock().unwrap().clone());
        v["age_s"] = json!(self.since.elapsed().as_secs());
        v
    }
}

impl Drop for Flow {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Receiver {
    args: Args,
    sdk: Sdk,
    flows: Mutex<HashMap<String, Flow>>,
}

impl Receiver {
    fn target(&self, flow_def: &str, renew: bool) -> Result<Value> {
        let def: Value = serde_json::from_str(flow_def).map_err(|e| anyhow!("flow definition: {e}"))?;
        let id = def["id"].as_str().filter(|s| s.len() == 36).ok_or_else(|| anyhow!("flow definition without an id"))?.to_string();
        let mut flows = self.flows.lock().unwrap();
        if let Some(f) = flows.get(&id) {
            if f.alive() && !renew {
                return Ok(json!({ "ok": true, "flow": id, "target_info": f.info, "port": f.port }));
            }
        }
        // Replace a stopped or renewed target: its flow stays, a new target
        // (new port, new keys) takes the sender's next connection.
        drop(flows.remove(&id));
        if flows.len() >= self.args.max_flows {
            let idle = flows.iter().min_by_key(|(_, f)| f.counters.last_ms.load(Ordering::Relaxed)).map(|(k, _)| k.clone());
            if let Some(k) = idle {
                tracing::info!(flow = %k, "dropping the longest idle flow");
                flows.remove(&k);
            }
        }
        let used: Vec<u16> = flows.values().map(|f| f.port).collect();
        let mut last_err = None;
        for port in (self.args.port_base..self.args.port_base.saturating_add(64)).filter(|p| !used.contains(p)) {
            let spec = IfaceSpec { node: self.args.node.clone(), service: Some(port.to_string()), provider: self.args.provider.clone() };
            match Target::open(&self.sdk, &self.args.domain, flow_def, &spec) {
                Ok(t) => {
                    let f = self.start(&id, &def, t, port)?;
                    let answer = json!({ "ok": true, "flow": id, "target_info": f.info, "port": port });
                    flows.insert(id, f);
                    return Ok(answer);
                }
                Err(e) => {
                    tracing::debug!(port, error = %e, "target not set up on this port");
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("no free fabric port")))
    }

    fn start(&self, id: &str, def: &Value, mut t: Target, port: u16) -> Result<Flow> {
        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(Counters::default());
        let error = Arc::new(Mutex::new(None));
        let label = def["label"].as_str().unwrap_or("").to_string();
        let media_type = def["media_type"].as_str().unwrap_or("").to_string();
        tracing::info!(flow = %id, label = %label, media_type = %media_type, port, reused = t.reused, "target ready");
        let info = t.info_string.clone();
        let (s, c, e, fid) = (stop.clone(), counters.clone(), error.clone(), id.to_string());
        let thread = std::thread::Builder::new().name(format!("target-{port}")).spawn(move || {
            if let Err(err) = t.run(&|| s.load(Ordering::Relaxed), &c) {
                tracing::warn!(flow = %fid, error = %err, "target stopped");
                *e.lock().unwrap() = Some(err.to_string());
            }
        })?;
        Ok(Flow { label, media_type, info, port, stop, thread: Some(thread), counters, error, since: Instant::now() })
    }

    fn status(&self) -> Value {
        let flows = self.flows.lock().unwrap();
        let mut list: Vec<Value> = flows.iter().map(|(id, f)| f.json(id)).collect();
        list.sort_by(|a, b| a["port"].as_u64().cmp(&b["port"].as_u64()));
        json!({ "ok": true, "domain": self.args.domain, "flows": list })
    }

    fn handle(&self, s: TcpStream) -> Result<()> {
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut line = String::new();
        BufReader::new((&s).take(proto::MAX_LINE)).read_line(&mut line)?;
        let req: Value = serde_json::from_str(line.trim()).map_err(|e| anyhow!("bad request: {e}"))?;
        let answer = match req["op"].as_str() {
            Some("target") => {
                let def = req["flow_def"].as_str().ok_or_else(|| anyhow!("`flow_def` missing"));
                def.and_then(|d| self.target(d, req["renew"].as_bool().unwrap_or(false)))
            }
            Some("status") => Ok(self.status()),
            other => Err(anyhow!("unknown op {other:?}")),
        };
        let answer = answer.unwrap_or_else(|e| {
            tracing::warn!(peer = ?s.peer_addr().ok(), error = %e, "request refused");
            json!({ "ok": false, "error": e.to_string() })
        });
        let mut out = answer.to_string();
        out.push('\n');
        (&s).write_all(out.as_bytes())?;
        Ok(())
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    std::fs::create_dir_all(&args.domain)?;
    let sdk = Sdk::load(&args.library, args.fabrics_library.as_deref())?;
    let listener = TcpListener::bind(&args.listen).map_err(|e| anyhow!("{}: {e}", args.listen))?;
    if args.max_flows == 0 {
        bail!("--max-flows must be at least 1");
    }
    tracing::info!(listen = %args.listen, domain = %args.domain, fabrics = %sdk.fab.path.display(), "receiver ready");
    let rx = Arc::new(Receiver { args, sdk, flows: Mutex::new(HashMap::new()) });

    let r = rx.clone();
    std::thread::spawn(move || {
        let mut last: HashMap<String, u64> = HashMap::new();
        let mut tick = 0u64;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            tick += 1;
            let status = r.status();
            if let Some(p) = &r.args.state {
                let tmp = p.with_extension("tmp");
                if std::fs::write(&tmp, format!("{status:#}\n")).is_ok() {
                    let _ = std::fs::rename(&tmp, p);
                }
            }
            if tick % 10 == 0 {
                for f in status["flows"].as_array().into_iter().flatten() {
                    let id = f["id"].as_str().unwrap_or("").to_string();
                    let n = f["transfers"].as_u64().unwrap_or(0);
                    let prev = last.insert(id.clone(), n).unwrap_or(n);
                    if n != prev {
                        tracing::info!(flow = %id, label = %f["label"].as_str().unwrap_or(""), per_s = (n - prev) as f64 / 10.0, "receiving");
                    }
                }
            }
        }
    });

    for s in listener.incoming() {
        let Ok(s) = s else { continue };
        let r = rx.clone();
        std::thread::spawn(move || {
            if let Err(e) = r.handle(s) {
                tracing::debug!(error = %e, "control connection");
            }
        });
    }
    Ok(())
}
