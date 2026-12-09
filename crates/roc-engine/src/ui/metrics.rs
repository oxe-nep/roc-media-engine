//! `GET /metrics`: Prometheus text format for VictoriaMetrics / Prometheus.
//!
//! Everything the UI shows as live numbers, flattened from the same JSON the
//! API serves, so a new counter in a status struct shows up here without
//! touching this file:
//!
//! - `roc_host_*`: CPU, memory, disk, GPU/NVENC (the `/api/system` sampler)
//! - `roc_channel_*{channel,name}`: state, recording, live encode, audio peaks
//! - `roc_st2110_port_*{leg,pci}`: DPDK port counters, link
//! - `roc_st2110_tx_pp_*{leg}`: mlx5 send-scheduler counters
//! - `roc_st2110_rx_*{input,kind,name}` and `..._rx_leg_*{...,leg}`: per input
//! - `roc_st2110_tx_*{output,kind,source}`: per output
//! - `roc_netif_*{iface}`: kernel interfaces
//!
//! Counters keep their names without `_total`; use `rate()` on them.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};

use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use serde_json::Value;

use crate::gst_task::run_blocking;
use crate::ui::AppState;

type JsonSource = Arc<dyn Fn() -> Value + Send + Sync>;

static ST2110: OnceLock<JsonSource> = OnceLock::new();

/// Register the ST 2110 status (`/api/st2110` JSON) as a metrics source.
pub fn set_st2110_source(f: impl Fn() -> Value + Send + Sync + 'static) {
    let _ = ST2110.set(Arc::new(f));
}

const LEGS: [&str; 2] = ["red", "blue"];

/// Samples grouped per metric name (the text format wants them together).
#[derive(Default)]
struct Prom {
    m: BTreeMap<String, Vec<String>>,
}

fn esc(v: &str) -> String {
    v.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

fn sane(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect()
}

impl Prom {
    fn put(&mut self, name: &str, labels: &[(&str, String)], v: f64) {
        if !v.is_finite() {
            return;
        }
        let l = if labels.is_empty() {
            String::new()
        } else {
            let parts: Vec<String> = labels.iter().map(|(k, v)| format!("{k}=\"{}\"", esc(v))).collect();
            format!("{{{}}}", parts.join(","))
        };
        let name = sane(name);
        self.m.entry(name.clone()).or_default().push(format!("{name}{l} {v}"));
    }

    /// Numbers and booleans of `v` (objects recursed, `_`-joined); arrays are
    /// left to the caller. `skip` names fields that are ids, not measurements.
    fn flat(&mut self, prefix: &str, v: &Value, labels: &[(&str, String)], skip: &[&str]) {
        let Value::Object(o) = v else { return };
        for (k, x) in o {
            if skip.contains(&k.as_str()) {
                continue;
            }
            let name = format!("{prefix}_{k}");
            match x {
                Value::Number(n) => {
                    if let Some(f) = n.as_f64() {
                        self.put(&name, labels, f);
                    }
                }
                Value::Bool(b) => self.put(&name, labels, if *b { 1.0 } else { 0.0 }),
                Value::Object(_) => self.flat(&name, x, labels, skip),
                _ => {}
            }
        }
    }

    fn render(self) -> String {
        let mut out = String::new();
        for (name, lines) in self.m {
            out.push_str(&format!("# TYPE {name} untyped\n"));
            for l in lines {
                out.push_str(&l);
                out.push('\n');
            }
        }
        out
    }
}

pub async fn handler(State(st): State<AppState>) -> impl IntoResponse {
    let body = run_blocking(move || collect(&st)).await;
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], body)
}

fn collect(st: &AppState) -> String {
    let mut p = Prom::default();
    p.put("roc_up", &[], 1.0);

    // Host / GPU.
    let snap = serde_json::to_value(st.sys.snapshot()).unwrap_or(Value::Null);
    p.flat("roc_host", &snap, &[], &["sampled_at_ms"]);
    if let Some(la) = snap["load_avg"].as_array() {
        for (i, w) in ["1", "5", "15"].iter().enumerate() {
            if let Some(v) = la.get(i).and_then(Value::as_f64) {
                p.put("roc_host_load", &[("window", format!("{w}m"))], v);
            }
        }
    }
    let h = st.orch.health();
    for k in ["nvenc_used", "nvenc_limit"] {
        if let Some(v) = h[k].as_f64() {
            p.put(&format!("roc_{k}"), &[], v);
        }
    }

    // Channels; ST 2110 inputs are named after the channel that uses them.
    let mut input_names: HashMap<u64, String> = HashMap::new();
    for c in st.orch.list_channels() {
        let ui_name = st.ui.rec_meta(c.id).name;
        let name = if ui_name.trim().is_empty() { c.name.clone() } else { ui_name };
        if let Ok(cfg) = st.orch.channel_config(c.id) {
            if let Some(n) = roc_pipelines::st2110_input_number(&cfg.device) {
                input_names.insert(n as u64, name.clone());
            }
        }
        let labels = [("channel", c.id.to_string()), ("name", name)];
        let v = serde_json::to_value(&c).unwrap_or(Value::Null);
        p.flat("roc_channel", &v, &labels, &["id", "preview_epoch"]);
        if let Some(s) = v["status"].as_str() {
            let mut l = labels.to_vec();
            l.push(("status", s.to_string()));
            p.put("roc_channel_state", &l, 1.0);
        }
        p.put("roc_channel_error", &labels, if c.last_error.is_some() { 1.0 } else { 0.0 });
        if let Some(peaks) = v["audio_peaks"].as_array() {
            for (i, x) in peaks.iter().enumerate() {
                if let Some(db) = x.as_f64() {
                    let mut l = labels.to_vec();
                    l.push(("ch", (i + 1).to_string()));
                    p.put("roc_channel_audio_peak_dbfs", &l, db);
                }
            }
        }
    }

    // ST 2110.
    if let Some(src) = ST2110.get() {
        st2110(&mut p, &src(), &input_names);
    }

    // Kernel interfaces.
    for i in roc_st2110::netif::host_interfaces() {
        let l = [("iface", i.name.clone())];
        let v = serde_json::to_value(&i).unwrap_or(Value::Null);
        p.flat("roc_netif", &v, &l, &[]);
        p.put("roc_netif_up", &l, if i.operstate == "up" { 1.0 } else { 0.0 });
    }
    p.render()
}

fn st2110(p: &mut Prom, v: &Value, names: &HashMap<u64, String>) {
    let rx = &v["rx"];
    p.put("roc_st2110_ready", &[], if rx["ready"].as_bool() == Some(true) { 1.0 } else { 0.0 });
    for (i, port) in rx["ports"].as_array().into_iter().flatten().enumerate() {
        let l = [
            ("leg", LEGS.get(i).map_or_else(|| i.to_string(), |s| s.to_string())),
            ("pci", port["pci"].as_str().unwrap_or_default().to_string()),
        ];
        p.flat("roc_st2110_port", port, &l, &[]);
    }
    for w in rx["workers"].as_array().into_iter().flatten() {
        let l = [("cpu", w["cpu"].to_string())];
        p.flat("roc_st2110_rx_worker", w, &l, &["cpu"]);
    }
    for (i, port) in rx["tx"]["ports"].as_array().into_iter().flatten().enumerate() {
        let l = [("leg", LEGS.get(i).map_or_else(|| i.to_string(), |s| s.to_string()))];
        p.flat("roc_st2110_tx_pp", &port["scheduler"], &l, &[]);
    }

    for s in v["streams"].as_array().into_iter().flatten() {
        let dev = s["device"].as_u64().unwrap_or(0);
        let labels = [
            ("input", dev.to_string()),
            ("kind", s["kind"].as_str().unwrap_or_default().to_string()),
            ("name", names.get(&dev).cloned().unwrap_or_else(|| format!("RX {dev}"))),
        ];
        let st = &s["status"];
        p.flat("roc_st2110_rx", st, &labels, &["stats", "ssrc"]);
        p.flat("roc_st2110_rx", &st["stats"], &labels, &["ssrc"]);
        for (i, leg) in st["stats"]["legs"].as_array().into_iter().flatten().enumerate() {
            let mut l = labels.to_vec();
            l.push(("leg", LEGS.get(i).map_or_else(|| i.to_string(), |s| s.to_string())));
            p.flat("roc_st2110_rx_leg", leg, &l, &["ssrc"]);
        }
    }
    p.put("roc_st2110_rx_failed", &[], v["failed"].as_array().map_or(0, Vec::len) as f64);

    for s in v["senders"].as_array().into_iter().flatten() {
        let labels = [
            ("output", s["device"].to_string()),
            ("kind", s["kind"].as_str().unwrap_or_default().to_string()),
            ("source", s["source"].as_str().unwrap_or_default().to_string()),
        ];
        p.flat("roc_st2110_tx", &s["status"], &labels, &[]);
    }
    p.put("roc_st2110_tx_failed", &[], v["senders_failed"].as_array().map_or(0, Vec::len) as f64);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn flattens_nested_numbers_and_bools() {
        let mut p = Prom::default();
        let v = json!({"ok": true, "frames": 5, "latency_ms": {"avg": 19.9}, "ssrc": 7, "name": "x"});
        p.flat("roc_t", &v, &[("input", "1".into())], &["ssrc"]);
        let out = p.render();
        assert!(out.contains("roc_t_ok{input=\"1\"} 1"));
        assert!(out.contains("roc_t_frames{input=\"1\"} 5"));
        assert!(out.contains("roc_t_latency_ms_avg{input=\"1\"} 19.9"));
        assert!(!out.contains("ssrc"));
        assert!(!out.contains("name"));
    }

    #[test]
    fn st2110_legs_and_ports() {
        let mut p = Prom::default();
        let v = json!({
            "rx": {"ready": true, "ports": [{"pci": "0000:01:00.0", "ibytes": 10, "link_up": true}],
                   "workers": [{"cpu": 3, "busy_pct": 12.5, "streams": 2}],
                   "tx": {"ports": [{"scheduler": {"jitter": 16}}]}},
            "streams": [{"device": 2, "kind": "video", "status": {"running": true, "units_per_sec": 50.0,
                "stats": {"frames": 9, "legs": [{"bytes": 1, "ssrc": 5}, {"bytes": 2}]}}}],
            "failed": [], "senders": [], "senders_failed": []
        });
        let names = HashMap::from([(2u64, "Cam \"A\"".to_string())]);
        st2110(&mut p, &v, &names);
        let out = p.render();
        assert!(out.contains("roc_st2110_port_ibytes{leg=\"red\",pci=\"0000:01:00.0\"} 10"));
        assert!(out.contains("roc_st2110_port_link_up{leg=\"red\",pci=\"0000:01:00.0\"} 1"));
        assert!(out.contains("roc_st2110_rx_worker_busy_pct{cpu=\"3\"} 12.5"));
        assert!(out.contains("roc_st2110_tx_pp_jitter{leg=\"red\"} 16"));
        assert!(out.contains("roc_st2110_rx_frames{input=\"2\",kind=\"video\",name=\"Cam \\\"A\\\"\"} 9"));
        assert!(out.contains("roc_st2110_rx_leg_bytes{input=\"2\",kind=\"video\",name=\"Cam \\\"A\\\"\",leg=\"blue\"} 2"));
        assert!(!out.contains("ssrc"));
    }
}
