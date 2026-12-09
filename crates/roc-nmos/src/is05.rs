//! IS-05 receiver state: staged/active parameters, PATCH validation and
//! activation. Pure logic (no I/O) so it can be unit-tested.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::model::{Format, Model};
use crate::senders::{self, SenderConn};
use crate::{sdp, tai};

/// Default RTP destination port when a leg is left on `auto` (DeckLink uses 5004).
pub const DEFAULT_PORT: u16 = 5004;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Activation {
    pub mode: Option<String>,
    pub requested_time: Option<String>,
    pub activation_time: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TransportFile {
    pub data: Option<String>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LegParams {
    /// Integer port or `"auto"`.
    pub destination_port: Value,
    /// Leg IP or `"auto"`.
    pub interface_ip: Value,
    pub multicast_ip: Option<String>,
    pub rtp_enabled: bool,
    pub source_ip: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ReceiverConn {
    pub activation: Activation,
    pub master_enable: bool,
    pub sender_id: Option<String>,
    pub transport_file: TransportFile,
    pub transport_params: Vec<LegParams>,
}

impl ReceiverConn {
    pub fn default_staged(legs: usize) -> Self {
        ReceiverConn {
            activation: Activation::default(),
            master_enable: false,
            sender_id: None,
            transport_file: TransportFile::default(),
            transport_params: (0..legs)
                .map(|_| LegParams {
                    destination_port: json!("auto"),
                    interface_ip: json!("auto"),
                    multicast_ip: None,
                    rtp_enabled: true,
                    source_ip: None,
                })
                .collect(),
        }
    }

    pub fn default_active(legs: &[String]) -> Self {
        resolve(&Self::default_staged(legs.len()), legs)
    }

    /// Port of leg `i` once resolved (active side).
    pub fn port(&self, i: usize) -> Option<u16> {
        self.transport_params
            .get(i)
            .and_then(|l| l.destination_port.as_u64())
            .map(|p| p as u16)
    }
}

/// Staged → active: replace every `auto` with the concrete value.
pub fn resolve(staged: &ReceiverConn, legs: &[String]) -> ReceiverConn {
    let mut a = staged.clone();
    for (i, leg) in a.transport_params.iter_mut().enumerate() {
        if leg.interface_ip == json!("auto") {
            leg.interface_ip = json!(legs.get(i).cloned().unwrap_or_default());
        }
        if leg.destination_port == json!("auto") {
            leg.destination_port = json!(DEFAULT_PORT);
        }
    }
    a
}

#[derive(Debug, PartialEq)]
pub struct PatchError {
    pub code: u16,
    pub msg: String,
}

fn bad(msg: impl Into<String>) -> PatchError {
    PatchError { code: 400, msg: msg.into() }
}

fn opt_str(v: &Value, what: &str) -> Result<Option<String>, PatchError> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(bad(format!("{what} must be a string or null"))),
    }
}

fn opt_ipv4(v: &Value, what: &str) -> Result<Option<String>, PatchError> {
    match opt_str(v, what)? {
        None => Ok(None),
        Some(s) if s.parse::<Ipv4Addr>().is_ok() => Ok(Some(s)),
        Some(s) => Err(bad(format!("{what} `{s}` is not an IPv4 address"))),
    }
}

/// Apply a PATCH body to `staged`. Returns the requested activation, if the
/// body had an `activation` object (its `activation_time` is left unset).
pub fn apply_patch(
    staged: &mut ReceiverConn,
    body: &Value,
    legs: &[String],
    format: Format,
) -> Result<Option<Activation>, PatchError> {
    let obj = body.as_object().ok_or_else(|| bad("body must be a JSON object"))?;
    for k in obj.keys() {
        if !matches!(
            k.as_str(),
            "sender_id" | "master_enable" | "activation" | "transport_file" | "transport_params"
        ) {
            return Err(bad(format!("unknown property `{k}`")));
        }
    }

    if let Some(v) = obj.get("sender_id") {
        staged.sender_id = opt_str(v, "sender_id")?;
    }
    if let Some(v) = obj.get("master_enable") {
        staged.master_enable = v.as_bool().ok_or_else(|| bad("master_enable must be a boolean"))?;
    }

    if let Some(tf) = obj.get("transport_file") {
        let tfo = tf.as_object().ok_or_else(|| bad("transport_file must be an object"))?;
        let data = opt_str(tfo.get("data").unwrap_or(&Value::Null), "transport_file.data")?;
        let typ = opt_str(tfo.get("type").unwrap_or(&Value::Null), "transport_file.type")?;
        if let Some(d) = &data {
            if typ.as_deref().is_some_and(|t| t != "application/sdp") {
                return Err(bad("transport_file.type must be application/sdp"));
            }
            let parsed = sdp::parse(d).map_err(|e| bad(format!("invalid SDP: {e}")))?;
            sdp::check_format(&parsed, format).map_err(|e| bad(e))?;
            for (i, leg) in staged.transport_params.iter_mut().enumerate() {
                match parsed.legs.get(i) {
                    Some(l) => {
                        leg.multicast_ip = l.multicast_ip.clone();
                        leg.source_ip = l.source_ip.clone();
                        if let Some(p) = l.destination_port {
                            leg.destination_port = json!(p);
                        }
                        leg.rtp_enabled = true;
                    }
                    // Single-leg SDP: secondary leg off.
                    None => leg.rtp_enabled = false,
                }
            }
        }
        staged.transport_file = TransportFile {
            type_: if data.is_some() {
                Some(typ.unwrap_or_else(|| "application/sdp".into()))
            } else {
                typ
            },
            data,
        };
    }

    // Explicit transport_params win over values derived from the SDP.
    if let Some(tp) = obj.get("transport_params") {
        let arr = tp.as_array().ok_or_else(|| bad("transport_params must be an array"))?;
        if arr.len() > legs.len() {
            return Err(bad(format!(
                "transport_params has {} entries; this receiver has {} legs",
                arr.len(),
                legs.len()
            )));
        }
        for (i, p) in arr.iter().enumerate() {
            let po = p.as_object().ok_or_else(|| bad("transport_params entries must be objects"))?;
            let leg = &mut staged.transport_params[i];
            for (k, v) in po {
                match k.as_str() {
                    "destination_port" => match v {
                        Value::String(s) if s == "auto" => leg.destination_port = v.clone(),
                        Value::Number(n) if n.as_u64().is_some_and(|x| (1..=65535).contains(&x)) => {
                            leg.destination_port = v.clone()
                        }
                        _ => return Err(bad("destination_port must be 1..65535 or \"auto\"")),
                    },
                    "interface_ip" => match v {
                        Value::String(s) if s == "auto" || *s == legs[i] => leg.interface_ip = v.clone(),
                        _ => {
                            return Err(bad(format!(
                                "interface_ip for leg {i} must be \"auto\" or {}",
                                legs[i]
                            )))
                        }
                    },
                    "multicast_ip" => leg.multicast_ip = opt_ipv4(v, "multicast_ip")?,
                    "source_ip" => leg.source_ip = opt_ipv4(v, "source_ip")?,
                    "rtp_enabled" => {
                        leg.rtp_enabled = v.as_bool().ok_or_else(|| bad("rtp_enabled must be a boolean"))?
                    }
                    other => return Err(bad(format!("unknown transport parameter `{other}`"))),
                }
            }
        }
    }

    parse_activation(obj.get("activation"))
}

/// The `activation` object of a PATCH body (`activation_time` left unset).
pub fn parse_activation(v: Option<&Value>) -> Result<Option<Activation>, PatchError> {
    match v {
        None => Ok(None),
        Some(a) => {
            let ao = a.as_object().ok_or_else(|| bad("activation must be an object"))?;
            let mode = opt_str(ao.get("mode").unwrap_or(&Value::Null), "activation.mode")?;
            let requested_time =
                opt_str(ao.get("requested_time").unwrap_or(&Value::Null), "activation.requested_time")?;
            if let Some(rt) = &requested_time {
                tai::parse(rt).ok_or_else(|| bad("requested_time must be \"<seconds>:<nanoseconds>\""))?;
            }
            match mode.as_deref() {
                None | Some("activate_immediate") => {}
                Some("activate_scheduled_absolute") | Some("activate_scheduled_relative") => {
                    if requested_time.is_none() {
                        return Err(bad("scheduled activation needs requested_time"));
                    }
                }
                Some(other) => return Err(bad(format!("unknown activation mode `{other}`"))),
            }
            Ok(Some(Activation { mode, requested_time, activation_time: None }))
        }
    }
}

pub fn is_scheduled(a: &Activation) -> bool {
    matches!(
        a.mode.as_deref(),
        Some("activate_scheduled_absolute") | Some("activate_scheduled_relative")
    )
}

#[derive(Clone, Debug)]
pub struct RecState {
    pub format: Format,
    pub device: u32,
    pub staged: ReceiverConn,
    pub active: ReceiverConn,
    /// IS-04 resource version; bumped on activation.
    pub version: String,
    /// Incremented to invalidate a pending scheduled activation.
    pub sched_gen: u64,
}

#[derive(Clone, Debug)]
pub struct SendState {
    pub staged: SenderConn,
    pub active: SenderConn,
    pub version: String,
    pub sched_gen: u64,
}

pub struct Store {
    pub legs: Vec<String>,
    pub receivers: BTreeMap<String, RecState>,
    pub senders: BTreeMap<String, SendState>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    receivers: BTreeMap<String, SavedRec>,
    #[serde(default)]
    senders: BTreeMap<String, SavedSend>,
}

#[derive(Serialize, Deserialize)]
struct SavedSend {
    staged: SenderConn,
    active: SenderConn,
    version: String,
}

#[derive(Serialize, Deserialize)]
struct SavedRec {
    staged: ReceiverConn,
    active: ReceiverConn,
    version: String,
}

impl Store {
    pub fn new(model: &Model) -> Store {
        let legs = model.leg_ips();
        let receivers = model
            .receivers
            .iter()
            .map(|r| {
                (
                    r.id.clone(),
                    RecState {
                        format: r.format,
                        device: r.device_index,
                        staged: ReceiverConn::default_staged(legs.len()),
                        active: ReceiverConn::default_active(&legs),
                        version: model.version.clone(),
                        sched_gen: 0,
                    },
                )
            })
            .collect();
        let senders = model
            .senders
            .iter()
            .map(|d| {
                let staged = SenderConn::default_staged(legs.len(), d.cfg.enabled);
                let active = senders::resolve(&staged, d, &legs);
                (
                    d.id.clone(),
                    SendState {
                        staged,
                        active,
                        version: model.version.clone(),
                        sched_gen: 0,
                    },
                )
            })
            .collect();
        Store { legs, receivers, senders }
    }

    /// Restore saved state for receivers that still exist. Pending scheduled
    /// activations are not restored.
    pub fn load(&mut self, path: &Path) -> anyhow::Result<usize> {
        if !path.exists() {
            return Ok(0);
        }
        let saved: Saved = serde_json::from_str(&std::fs::read_to_string(path)?)?;
        let mut n = 0;
        for (id, s) in saved.receivers {
            if let Some(r) = self.receivers.get_mut(&id) {
                if s.active.transport_params.len() != self.legs.len() {
                    continue;
                }
                r.staged = s.staged;
                r.staged.activation = Activation::default();
                r.active = s.active;
                r.version = s.version;
                n += 1;
            }
        }
        for (id, s) in saved.senders {
            if let Some(r) = self.senders.get_mut(&id) {
                if s.active.transport_params.len() != self.legs.len() {
                    continue;
                }
                r.staged = s.staged;
                r.staged.activation = Activation::default();
                r.active = s.active;
                r.version = s.version;
                n += 1;
            }
        }
        Ok(n)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let saved = Saved {
            receivers: self
                .receivers
                .iter()
                .map(|(id, r)| {
                    let mut staged = r.staged.clone();
                    staged.activation = Activation::default();
                    (id.clone(), SavedRec { staged, active: r.active.clone(), version: r.version.clone() })
                })
                .collect(),
            senders: self
                .senders
                .iter()
                .map(|(id, r)| {
                    let mut staged = r.staged.clone();
                    staged.activation = Activation::default();
                    (id.clone(), SavedSend { staged, active: r.active.clone(), version: r.version.clone() })
                })
                .collect(),
        };
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&saved)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Make `staged` active now (or at a scheduled time that has arrived).
/// Returns the activation block as it should be reported.
pub fn activate(rec: &mut RecState, legs: &[String], mode: &str, requested: Option<String>) -> Activation {
    let t = tai::now_str();
    let act = Activation {
        mode: Some(mode.to_string()),
        requested_time: requested,
        activation_time: Some(t.clone()),
    };
    rec.active = resolve(&rec.staged, legs);
    rec.active.activation = act.clone();
    rec.staged.activation = Activation::default();
    rec.version = t;
    act
}

/// Sender counterpart of [`activate`].
pub fn activate_sender(st: &mut SendState, def: &senders::SenderDef, legs: &[String], mode: &str, requested: Option<String>) -> Activation {
    let t = tai::now_str();
    let act = Activation { mode: Some(mode.to_string()), requested_time: requested, activation_time: Some(t.clone()) };
    st.active = senders::resolve(&st.staged, def, legs);
    st.active.activation = act.clone();
    st.staged.activation = Activation::default();
    st.version = t;
    act
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legs() -> Vec<String> {
        vec!["192.0.2.42".into(), "198.51.100.42".into()]
    }

    const SDP: &str = "v=0\r\na=group:DUP primary secondary\r\n\
m=video 20009 RTP/AVP 96\r\nc=IN IP4 232.0.0.10/32\r\na=source-filter: incl IN IP4 232.0.0.10 192.0.2.10\r\n\
a=rtpmap:96 raw/90000\r\na=mid:primary\r\n\
m=video 20009 RTP/AVP 96\r\nc=IN IP4 234.0.0.10/32\r\na=source-filter: incl IN IP4 234.0.0.10 198.51.100.10\r\n\
a=rtpmap:96 raw/90000\r\na=mid:secondary\r\n";

    fn rec() -> RecState {
        RecState {
            format: Format::Video,
            device: 1,
            staged: ReceiverConn::default_staged(2),
            active: ReceiverConn::default_active(&legs()),
            version: "0:0".into(),
            sched_gen: 0,
        }
    }

    #[test]
    fn defaults_match_decklink() {
        let a = ReceiverConn::default_active(&legs());
        assert_eq!(a.transport_params[0].destination_port, json!(5004));
        assert_eq!(a.transport_params[1].interface_ip, json!("198.51.100.42"));
        assert!(!a.master_enable);
        let s = serde_json::to_value(ReceiverConn::default_staged(2)).unwrap();
        assert_eq!(s["transport_file"], json!({"data": null, "type": null}));
        assert_eq!(s["transport_params"][0]["destination_port"], json!("auto"));
    }

    #[test]
    fn tfc_style_sdp_patch_then_immediate() {
        let mut r = rec();
        let body = json!({
            "sender_id": null,
            "master_enable": true,
            "activation": {"mode": "activate_immediate", "requested_time": null},
            "transport_file": {"data": SDP, "type": "application/sdp"},
        });
        let act = apply_patch(&mut r.staged, &body, &legs(), Format::Video).unwrap().unwrap();
        assert_eq!(act.mode.as_deref(), Some("activate_immediate"));
        let reported = activate(&mut r, &legs(), "activate_immediate", None);
        assert!(reported.activation_time.is_some());
        let a = &r.active;
        assert!(a.master_enable);
        assert_eq!(a.transport_params[0].multicast_ip.as_deref(), Some("232.0.0.10"));
        assert_eq!(a.transport_params[0].source_ip.as_deref(), Some("192.0.2.10"));
        assert_eq!(a.transport_params[0].interface_ip, json!("192.0.2.42"));
        assert_eq!(a.transport_params[1].multicast_ip.as_deref(), Some("234.0.0.10"));
        assert_eq!(a.port(1), Some(20009));
        assert_eq!(r.staged.activation, Activation::default());
    }

    #[test]
    fn explicit_params_override_sdp_and_validate() {
        let mut r = rec();
        let body = json!({
            "transport_file": {"data": SDP, "type": "application/sdp"},
            "transport_params": [{"destination_port": 6000}, {"rtp_enabled": false}],
        });
        assert_eq!(apply_patch(&mut r.staged, &body, &legs(), Format::Video).unwrap(), None);
        assert_eq!(r.staged.transport_params[0].destination_port, json!(6000));
        assert!(!r.staged.transport_params[1].rtp_enabled);

        for bad_body in [
            json!({"nope": 1}),
            json!({"transport_params": [{"interface_ip": "10.0.0.1"}]}),
            json!({"transport_params": [{}, {}, {}]}),
            json!({"transport_params": [{"multicast_ip": "not-an-ip"}]}),
            json!({"activation": {"mode": "activate_scheduled_relative"}}),
            json!({"activation": {"mode": "bogus"}}),
            json!({"transport_file": {"data": SDP.replace("raw/90000", "L24/48000/2").replace("m=video", "m=audio"), "type": "application/sdp"}}),
        ] {
            let mut s = ReceiverConn::default_staged(2);
            assert_eq!(apply_patch(&mut s, &bad_body, &legs(), Format::Video).unwrap_err().code, 400, "{bad_body}");
        }
    }

    #[test]
    fn save_and_load_roundtrip() {
        let model = crate::model::Model::build(&crate::model::tests::cfg(), "test", "1:0".into());
        let mut store = Store::new(&model);
        let id = model.receivers[0].id.clone();
        let legs = store.legs.clone();
        {
            let r = store.receivers.get_mut(&id).unwrap();
            apply_patch(&mut r.staged, &json!({"master_enable": true, "transport_file": {"data": SDP}}), &legs, Format::Video).unwrap();
            activate(r, &legs, "activate_immediate", None);
        }
        let dir = std::env::temp_dir().join(format!("roc-nmos-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        store.save(&path).unwrap();
        let mut fresh = Store::new(&model);
        assert_eq!(fresh.load(&path).unwrap(), 24);
        let r = &fresh.receivers[&id];
        assert!(r.active.master_enable);
        assert_eq!(r.active.transport_params[1].multicast_ip.as_deref(), Some("234.0.0.10"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
