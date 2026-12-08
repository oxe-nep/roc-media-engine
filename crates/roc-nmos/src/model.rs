//! Static NMOS resource model: one node, N devices, three receivers each.
//!
//! Naming, descriptions and tags copy what a Blackmagic DeckLink IP 100G
//! publishes, so TFC groups and labels this node like the cards it routes.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use roc_config::NmosConfig;

use crate::senders::SenderDef;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Video,
    Audio,
    Data,
}

impl Format {
    pub const ALL: [Format; 3] = [Format::Video, Format::Audio, Format::Data];

    pub fn urn(self) -> &'static str {
        match self {
            Format::Video => "urn:x-nmos:format:video",
            Format::Audio => "urn:x-nmos:format:audio",
            Format::Data => "urn:x-nmos:format:data",
        }
    }

    /// Word used in DeckLink group hints (`Receive0:Video:device`).
    pub fn word(self) -> &'static str {
        match self {
            Format::Video => "Video",
            Format::Audio => "Audio",
            Format::Data => "Data",
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Format::Video => "video",
            Format::Audio => "audio",
            Format::Data => "data",
        }
    }
}

#[derive(Clone, Debug)]
pub struct InterfaceDef {
    pub name: String,
    /// MAC as NMOS wants it: `b8-3f-d2-2a-02-c8`.
    pub mac: String,
    pub ip: String,
}

#[derive(Clone, Debug)]
pub struct DeviceDef {
    pub index: u32,
    pub id: String,
    pub label: String,
    pub senders: Vec<String>,
    pub receivers: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ReceiverDef {
    pub id: String,
    pub device_index: u32,
    pub device_id: String,
    pub format: Format,
    pub label: String,
    pub description: String,
    pub tags: Value,
}

#[derive(Clone, Debug)]
pub struct Model {
    pub node_id: String,
    pub label: String,
    pub hostname: String,
    pub api_host: String,
    pub api_port: u16,
    pub version: String,
    pub interfaces: Vec<InterfaceDef>,
    pub devices: Vec<DeviceDef>,
    pub receivers: Vec<ReceiverDef>,
    pub senders: Vec<SenderDef>,
}

/// Stable id: UUIDv5 of `"<seed>/<path>"` under a fixed engine namespace.
fn uid(seed: &str, path: &str) -> String {
    let ns = Uuid::new_v5(&Uuid::NAMESPACE_URL, b"urn:x-roc:roc-media-engine:nmos");
    Uuid::new_v5(&ns, format!("{seed}/{path}").as_bytes()).to_string()
}

fn read_mac(netdev: &str) -> String {
    std::fs::read_to_string(format!("/sys/class/net/{netdev}/address"))
        .map(|s| s.trim().replace(':', "-").to_ascii_lowercase())
        .unwrap_or_else(|_| "00-00-00-00-00-00".into())
}

impl Model {
    pub fn build(cfg: &NmosConfig, seed: &str, version: String) -> Model {
        let node_id = uid(seed, "node");
        let count = cfg.device_count.max(1);
        let mut devices = Vec::new();
        let mut receivers = Vec::new();
        let mut senders = Vec::new();
        for n in 1..=count {
            let device_id = uid(seed, &format!("device/{n}"));
            let label = format!("{} ({n})", cfg.device_label_prefix);
            let mut ids = Vec::new();
            for f in Format::ALL {
                let id = uid(seed, &format!("device/{n}/receiver/{}", f.slug()));
                // DeckLink quirk: audio/anc descriptions use the *node* label.
                let description = match f {
                    Format::Video => label.clone(),
                    Format::Audio => format!("{} {n}/Audio", cfg.node_label),
                    Format::Data => format!("{} {n}/Ancillary", cfg.node_label),
                };
                receivers.push(ReceiverDef {
                    id: id.clone(),
                    device_index: n,
                    device_id: device_id.clone(),
                    format: f,
                    label: label.clone(),
                    description,
                    tags: json!({
                        "urn:blackmagic-design:sendreceive:index": [format!("{n}/{count}")],
                        "urn:x-nmos:tag:grouphint/v1.0": [format!("Receive{}:{}:device", n - 1, f.word())],
                    }),
                });
                ids.push(id);
            }
            let mut sender_ids = Vec::new();
            if let Some(sc) = cfg.senders.iter().find(|s| s.device == n) {
                // DeckLink outputs: video, audio (no ancillary yet).
                for f in [Format::Video, Format::Audio] {
                    let word = match f {
                        Format::Data => "Ancillary",
                        other => other.word(),
                    };
                    let id = uid(seed, &format!("device/{n}/sender/{}", f.slug()));
                    senders.push(SenderDef {
                        id: id.clone(),
                        flow_id: uid(seed, &format!("device/{n}/flow/{}", f.slug())),
                        source_id: uid(seed, &format!("device/{n}/source/{}", f.slug())),
                        device_index: n,
                        device_id: device_id.clone(),
                        format: f,
                        label: label.clone(),
                        description: format!("{label}: {word}"),
                        tags: json!({
                            "urn:blackmagic-design:sendreceive:index": [format!("{n}/{count}")],
                            "urn:x-nmos:tag:grouphint/v1.0": [format!("Transmit{}:{}:device", n - 1, f.word())],
                        }),
                        cfg: sc.clone(),
                        video: Default::default(),
                    });
                    sender_ids.push(id);
                }
            }
            devices.push(DeviceDef {
                index: n,
                id: device_id,
                label,
                senders: sender_ids,
                receivers: ids,
            });
        }
        Model {
            node_id,
            label: cfg.node_label.clone(),
            hostname: cfg.hostname.clone(),
            api_host: cfg.api_host.clone(),
            api_port: cfg.api_port,
            version,
            interfaces: cfg
                .interfaces
                .iter()
                .map(|i| InterfaceDef {
                    name: i.name.clone(),
                    mac: read_mac(&i.netdev),
                    ip: i.ip.clone(),
                })
                .collect(),
            devices,
            receivers,
            senders,
        }
    }

    pub fn sender(&self, id: &str) -> Option<&SenderDef> {
        self.senders.iter().find(|s| s.id == id)
    }

    pub fn receiver(&self, id: &str) -> Option<&ReceiverDef> {
        self.receivers.iter().find(|r| r.id == id)
    }

    pub fn device(&self, id: &str) -> Option<&DeviceDef> {
        self.devices.iter().find(|d| d.id == id)
    }

    pub fn leg_ips(&self) -> Vec<String> {
        self.interfaces.iter().map(|i| i.ip.clone()).collect()
    }

    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.api_host, self.api_port)
    }

    pub fn device_json(&self, d: &DeviceDef) -> Value {
        let base = self.base_url();
        json!({
            "id": d.id,
            "version": self.version,
            "label": d.label,
            "description": "",
            "tags": {},
            "type": "urn:x-nmos:device:generic",
            "node_id": self.node_id,
            "senders": d.senders,
            "receivers": d.receivers,
            "controls": [
                {"href": format!("{base}/x-nmos/connection/v1.0"), "type": "urn:x-nmos:control:sr-ctrl/v1.0", "authorization": false},
                {"href": format!("{base}/x-nmos/connection/v1.1"), "type": "urn:x-nmos:control:sr-ctrl/v1.1", "authorization": false},
            ],
        })
    }

    /// IS-05 constraints: one entry per leg, `interface_ip` pinned to that leg.
    pub fn constraints_json(&self) -> Value {
        Value::Array(
            self.interfaces
                .iter()
                .map(|i| {
                    json!({
                        "destination_port": {},
                        "interface_ip": {"enum": [i.ip]},
                        "multicast_ip": {},
                        "rtp_enabled": {},
                        "source_ip": {},
                    })
                })
                .collect(),
        )
    }
}

fn rate(n: u32, d: u32) -> Value {
    json!({"numerator": n, "denominator": d})
}

/// What the engine's ST 2110-20 path will take: HD 4:2:2, 8/10-bit, raw.
pub fn caps(format: Format) -> Value {
    match format {
        Format::Video => {
            let hd = |label: &str, w: u32, h: u32, interlace: &str, rates: Vec<Value>| {
                json!({
                    "urn:x-nmos:cap:meta:label": label,
                    "urn:x-nmos:cap:format:frame_width": {"enum": [w]},
                    "urn:x-nmos:cap:format:frame_height": {"enum": [h]},
                    "urn:x-nmos:cap:format:interlace_mode": {"enum": [interlace]},
                    "urn:x-nmos:cap:format:grain_rate": {"enum": rates},
                    "urn:x-nmos:cap:format:color_sampling": {"enum": ["YCbCr-4:2:2"]},
                    "urn:x-nmos:cap:format:component_depth": {"enum": [8, 10]},
                    "urn:x-nmos:cap:format:colorspace": {"enum": ["BT709"]},
                    "urn:x-nmos:cap:format:transfer_characteristic": {"enum": ["SDR"]},
                })
            };
            json!({
                "media_types": ["video/raw"],
                "constraint_sets": [
                    hd("1080p", 1920, 1080, "progressive", vec![
                        rate(24000, 1001), rate(24, 1), rate(25, 1), rate(30000, 1001), rate(30, 1),
                        rate(50, 1), rate(60000, 1001), rate(60, 1)]),
                    hd("1080i", 1920, 1080, "interlaced_tff", vec![rate(25, 1), rate(30000, 1001), rate(30, 1)]),
                    hd("720p", 1280, 720, "progressive", vec![rate(50, 1), rate(60000, 1001), rate(60, 1)]),
                ],
                "version": "0:0",
            })
        }
        Format::Audio => json!({
            "media_types": ["audio/L24"],
            "constraint_sets": [
                {
                    "urn:x-nmos:cap:format:channel_count": {"minimum": 1, "maximum": 64},
                    "urn:x-nmos:cap:format:sample_depth": {"enum": [16, 24]},
                    "urn:x-nmos:cap:format:sample_rate": {"enum": [rate(48000, 1)]},
                    "urn:x-nmos:cap:transport:packet_time": {"enum": [0.125]},
                },
                {
                    "urn:x-nmos:cap:format:channel_count": {"minimum": 1, "maximum": 64},
                    "urn:x-nmos:cap:format:sample_depth": {"enum": [16, 24]},
                    "urn:x-nmos:cap:format:sample_rate": {"enum": [rate(48000, 1)]},
                    "urn:x-nmos:cap:meta:preference": -1,
                    "urn:x-nmos:cap:transport:packet_time": {"enum": [1.0]},
                },
            ],
            "version": "0:0",
        }),
        Format::Data => json!({"media_types": ["video/smpte291"]}),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use roc_config::NmosInterface;

    pub(crate) fn cfg() -> NmosConfig {
        NmosConfig {
            bind: vec!["127.0.0.1:0".into()],
            api_host: "192.0.2.42".into(),
            api_port: 80,
            node_label: "DeckLink IP 100G (1)".into(),
            hostname: "DeckLink-IP-100G-1".into(),
            device_label_prefix: "DeckLink IP 100G".into(),
            device_count: 8,
            id_seed: Some("test".into()),
            interfaces: vec![
                NmosInterface { name: "100G_QSFPA".into(), netdev: "nonexistent0".into(), ip: "192.0.2.42".into() },
                NmosInterface { name: "100G_QSFPB".into(), netdev: "nonexistent1".into(), ip: "198.51.100.42".into() },
            ],
            ptp_domain: 127,
            ptp_uds: vec![],
            state_file: "nmos-state.json".into(),
            senders: vec![],
        }
    }

    #[test]
    fn decklink_shaped_model() {
        let m = Model::build(&cfg(), "test", "1:0".into());
        assert_eq!(m.devices.len(), 8);
        assert_eq!(m.receivers.len(), 24);
        assert_eq!(m.devices[2].label, "DeckLink IP 100G (3)");
        let audio3 = m.receivers.iter().find(|r| r.device_index == 3 && r.format == Format::Audio).unwrap();
        assert_eq!(audio3.description, "DeckLink IP 100G (1) 3/Audio");
        assert_eq!(audio3.tags["urn:x-nmos:tag:grouphint/v1.0"][0], "Receive2:Audio:device");
        assert_eq!(audio3.tags["urn:blackmagic-design:sendreceive:index"][0], "3/8");
        // Ids are stable across builds and unique.
        let again = Model::build(&cfg(), "test", "2:0".into());
        assert_eq!(m.node_id, again.node_id);
        assert_eq!(m.receivers[5].id, again.receivers[5].id);
        let mut ids: Vec<_> = m.receivers.iter().map(|r| r.id.clone()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 24);
        assert_eq!(m.constraints_json()[1]["interface_ip"]["enum"][0], "198.51.100.42");
    }

    #[test]
    fn configured_device_gets_video_and_audio_senders() {
        let mut c = cfg();
        c.senders = vec![roc_config::NmosSender {
            device: 2,
            source: "test".into(),
            ident: None,
            video_multicast: vec!["239.0.0.101".into(), "239.1.0.101".into()],
            video_port: 20000,
            audio_multicast: vec!["239.0.1.101".into(), "239.1.1.101".into()],
            audio_port: 30000,
            audio_channels: 16,
                video_format: None,
            enabled: true,
        }];
        let m = Model::build(&c, "test", "1:0".into());
        assert_eq!(m.senders.len(), 2);
        assert_eq!(m.devices[1].senders.len(), 2);
        assert!(m.devices[0].senders.is_empty());
        let v = &m.senders[0];
        assert_eq!(v.description, "DeckLink IP 100G (2): Video");
        assert_eq!(v.tags["urn:x-nmos:tag:grouphint/v1.0"][0], "Transmit1:Video:device");
        assert_eq!(m.senders[1].description, "DeckLink IP 100G (2): Audio");
        assert_ne!(v.flow_id, v.source_id);
    }
}
