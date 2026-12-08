//! Keeps the receive path in step with NMOS: every enabled video or audio
//! receiver with a routed leg becomes a stream; a changed route restarts it, a
//! disabled one stops it.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use roc_config::{NmosConfig, St2110Config};
use roc_nmos::{ActiveReceiver, Format, NmosNode};
use serde::Serialize;
use serde_json::{json, Value};

use crate::assembler::LEGS;
use crate::rx::{self, Rx, RxConfig};
use crate::stream::{
    AudioDepay, Depacketizer, Essence, Kind, LegSpec, StreamKey, StreamSpec, StreamStatus, VideoDepay,
};

struct Running {
    spec: StreamSpec,
    status: Arc<Mutex<StreamStatus>>,
}

#[derive(Clone, Debug, Serialize)]
struct Failed {
    receiver_id: String,
    error: String,
}

pub struct Service {
    rx: Option<Rx>,
    init_error: Option<String>,
    snapshot_dir: Option<PathBuf>,
    running: Mutex<BTreeMap<StreamKey, Running>>,
    failed: Mutex<BTreeMap<StreamKey, Failed>>,
}

fn sysfs(netdev: &str, leaf: &str) -> std::io::Result<String> {
    std::fs::read_to_string(format!("/sys/class/net/{netdev}/device/{leaf}")).map(|s| s.trim().to_string())
}

fn pci_of(netdev: &str) -> Result<String, String> {
    let link = std::fs::read_link(format!("/sys/class/net/{netdev}/device"))
        .map_err(|e| format!("{netdev}: no PCI device ({e})"))?;
    link.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("{netdev}: bad device link"))
}

fn rx_config(nmos: &NmosConfig, cfg: &St2110Config) -> Result<RxConfig, String> {
    let mut pci = Vec::new();
    for i in nmos.interfaces.iter().take(LEGS) {
        pci.push(pci_of(&i.netdev)?);
    }
    if pci.is_empty() {
        return Err("nmos.interfaces is empty".into());
    }
    let numa_node = nmos
        .interfaces
        .first()
        .and_then(|i| sysfs(&i.netdev, "numa_node").ok())
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|n| *n >= 0)
        .unwrap_or(0) as u32;
    Ok(RxConfig {
        pci,
        numa_node,
        rx_cpu: cfg.rx_cpu,
        socket_mem_mb: cfg.socket_mem_mb,
        queues: cfg.queues,
        igmp_join: cfg.igmp_join,
        eal_args: cfg.eal_args.clone(),
    })
}

fn kind_of(f: Format) -> Option<Kind> {
    match f {
        Format::Video => Some(Kind::Video),
        Format::Audio => Some(Kind::Audio),
        Format::Data => None,
    }
}

fn legs_of(r: &ActiveReceiver) -> Result<[Option<LegSpec>; LEGS], String> {
    let mut legs: [Option<LegSpec>; LEGS] = Default::default();
    for (i, lp) in r.conn.transport_params.iter().enumerate().take(LEGS) {
        if !lp.rtp_enabled {
            continue;
        }
        let Some(group) = lp.multicast_ip.as_deref() else { continue };
        let group: Ipv4Addr = group.parse().map_err(|_| format!("leg {i}: bad multicast_ip {group}"))?;
        if !group.is_multicast() {
            return Err(format!("leg {i}: {group} is not multicast (unicast receive not supported)"));
        }
        let source = match lp.source_ip.as_deref() {
            Some(s) => Some(s.parse::<Ipv4Addr>().map_err(|_| format!("leg {i}: bad source_ip {s}"))?),
            None => None,
        };
        let port = lp
            .destination_port
            .as_u64()
            .filter(|p| *p > 0 && *p <= 65535)
            .ok_or_else(|| format!("leg {i}: bad destination_port {}", lp.destination_port))? as u16;
        let interface_ip = lp
            .interface_ip
            .as_str()
            .and_then(|s| s.parse::<Ipv4Addr>().ok())
            .ok_or_else(|| format!("leg {i}: bad interface_ip {}", lp.interface_ip))?;
        legs[i] = Some(LegSpec { group, source, port, interface_ip });
    }
    if legs.iter().all(Option::is_none) {
        return Err("enabled but no leg has a multicast address".into());
    }
    Ok(legs)
}

/// What NMOS says should be running: (device, kind) → spec (or why it can't run).
fn desired(active: &[ActiveReceiver]) -> BTreeMap<StreamKey, Result<StreamSpec, Failed>> {
    let mut out = BTreeMap::new();
    for r in active {
        let Some(kind) = kind_of(r.format) else { continue };
        if !r.conn.master_enable {
            continue;
        }
        let spec = (|| {
            let legs = legs_of(r)?;
            let sdp = r.conn.transport_file.data.as_deref().ok_or("no SDP (transport_file) staged")?;
            let essence = match kind {
                Kind::Video => Essence::Video(crate::format::parse_sdp(sdp)?),
                Kind::Audio => Essence::Audio(crate::audio::parse_sdp(sdp)?),
            };
            Ok(StreamSpec { device: r.device, receiver_id: r.receiver_id.clone(), legs, essence })
        })();
        let spec = spec.map_err(|error: String| Failed { receiver_id: r.receiver_id.clone(), error });
        out.insert((r.device, kind), spec);
    }
    out
}

impl Service {
    /// Start DPDK (blocking; call from a blocking context) and return the service.
    fn init(nmos: &NmosConfig, cfg: &St2110Config, hls_dir: &Path) -> Service {
        let snapshot_dir = cfg.snapshots.then(|| hls_dir.join("st2110"));
        let (rx, init_error) = match rx_config(nmos, cfg).and_then(rx::start) {
            Ok(rx) => (Some(rx), None),
            Err(e) => {
                tracing::error!(error = %e, "ST 2110 receive path unavailable");
                (None, Some(e))
            }
        };
        Service {
            rx,
            init_error,
            snapshot_dir,
            running: Mutex::new(BTreeMap::new()),
            failed: Mutex::new(BTreeMap::new()),
        }
    }

    fn make_depay(&self, spec: &StreamSpec, status: Arc<Mutex<StreamStatus>>) -> Result<Box<dyn Depacketizer>, String> {
        match &spec.essence {
            Essence::Video(fmt) => {
                #[cfg(feature = "gst")]
                let sink: Box<dyn crate::stream::FrameSink> = {
                    let snap = self.snapshot_dir.as_ref().map(|d| d.join(format!("rx{}.jpg", spec.device)));
                    Box::new(
                        crate::gst_sink::GstSink::new(spec.device, fmt, snap.as_deref())
                            .map_err(|e| format!("{e:#}"))?,
                    )
                };
                #[cfg(not(feature = "gst"))]
                let sink: Box<dyn crate::stream::FrameSink> = {
                    let _ = &self.snapshot_dir;
                    Box::new(crate::stream::NullSink)
                };
                Ok(Box::new(VideoDepay::new(spec.device, fmt.clone(), sink, status)))
            }
            Essence::Audio(fmt) => {
                #[cfg(feature = "gst")]
                let sink: Box<dyn crate::stream::AudioSink> =
                    Box::new(crate::gst_sink::GstAudioSink::new(spec.device).map_err(|e| format!("{e:#}"))?);
                #[cfg(not(feature = "gst"))]
                let sink: Box<dyn crate::stream::AudioSink> = Box::new(crate::stream::NullSink);
                Ok(Box::new(AudioDepay::new(fmt.clone(), sink, status)))
            }
        }
    }

    /// Bring running streams in line with NMOS. Blocking.
    fn reconcile(&self, active: &[ActiveReceiver]) {
        let want = desired(active);
        let Some(rx) = &self.rx else {
            let mut failed = self.failed.lock();
            failed.clear();
            for (key, w) in want {
                let receiver_id = match &w {
                    Ok(s) => s.receiver_id.clone(),
                    Err(f) => f.receiver_id.clone(),
                };
                let error = self.init_error.clone().unwrap_or_default();
                failed.insert(key, Failed { receiver_id, error });
            }
            return;
        };

        let mut running = self.running.lock();
        let mut failed = self.failed.lock();
        failed.retain(|key, _| want.contains_key(key));

        // Stop what is no longer wanted or has changed.
        let stale: Vec<StreamKey> = running
            .iter()
            .filter(|(key, r)| !matches!(want.get(key), Some(Ok(s)) if *s == r.spec))
            .map(|(key, _)| *key)
            .collect();
        for key in stale {
            rx.stop_stream(key);
            running.remove(&key);
        }

        for (key, w) in want {
            match w {
                Err(f) => {
                    if failed.get(&key).map(|x| &x.error) != Some(&f.error) {
                        tracing::warn!(device = key.0, kind = ?key.1, error = %f.error, "ST 2110: receiver not started");
                    }
                    failed.insert(key, f);
                }
                Ok(_) if running.contains_key(&key) => {}
                Ok(spec) => {
                    let status = Arc::new(Mutex::new(StreamStatus::default()));
                    let started = self
                        .make_depay(&spec, status.clone())
                        .and_then(|depay| rx.start_stream(spec.clone(), depay, status.clone()));
                    match started {
                        Ok(()) => {
                            failed.remove(&key);
                            running.insert(key, Running { spec, status });
                        }
                        Err(error) => {
                            tracing::error!(device = key.0, kind = ?key.1, %error, "ST 2110: receiver start failed");
                            if key.1 == Kind::Video {
                                roc_pipelines::publish_st2110_input(key.0, None);
                            }
                            failed.insert(key, Failed { receiver_id: spec.receiver_id, error });
                        }
                    }
                }
            }
        }
    }

    pub fn status_json(&self) -> Value {
        let running = self.running.lock();
        let failed = self.failed.lock();
        let streams: Vec<Value> = running
            .iter()
            .map(|((dev, kind), r)| {
                let (inter, snapshot) = match kind {
                    Kind::Video => (
                        roc_pipelines::st2110_inter_channel(*dev),
                        self.snapshot_dir.as_ref().map(|_| format!("/hls/st2110/rx{dev}.jpg")),
                    ),
                    Kind::Audio => (roc_pipelines::st2110_audio_channel(*dev), None),
                };
                json!({
                    "device": dev,
                    "kind": kind,
                    "receiver_id": r.spec.receiver_id,
                    "format": r.spec.describe(),
                    "legs": r.spec.legs,
                    "inter_channel": inter,
                    "snapshot": snapshot,
                    "status": *r.status.lock(),
                })
            })
            .collect();
        let failed: Vec<Value> = failed
            .iter()
            .map(|((dev, kind), f)| json!({"device": dev, "kind": kind, "receiver_id": f.receiver_id, "error": f.error}))
            .collect();
        json!({
            "rx": self.rx.as_ref().map(|r| serde_json::to_value(&*r.status.lock()).unwrap_or(Value::Null)),
            "init_error": self.init_error,
            "streams": streams,
            "failed": failed,
        })
    }
}

/// Start the receive path and follow NMOS. Returns once DPDK is up (or failed).
pub async fn start(
    node: Arc<NmosNode>,
    nmos: NmosConfig,
    cfg: St2110Config,
    hls_dir: PathBuf,
) -> Arc<Service> {
    let svc = tokio::task::spawn_blocking(move || Arc::new(Service::init(&nmos, &cfg, &hls_dir)))
        .await
        .expect("st2110 init task panicked");

    let mut changes = node.subscribe();
    let s = svc.clone();
    tokio::spawn(async move {
        loop {
            let active = node.active_receivers();
            let s2 = s.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || s2.reconcile(&active)).await {
                tracing::error!(error = %e, "ST 2110 reconcile panicked");
            }
            if changes.changed().await.is_err() {
                break;
            }
        }
    });
    svc
}

#[cfg(test)]
mod tests {
    use super::*;
    use roc_nmos::{Activation, LegParams, ReceiverConn, TransportFile};

    const VIDEO_SDP: &str = "v=0\r\nm=video 20000 RTP/AVP 96\r\na=fmtp:96 width=1920; height=1080; exactframerate=50; sampling=YCbCr-4:2:2; depth=10\r\n";
    const AUDIO_SDP: &str = "v=0\r\nm=audio 30000 RTP/AVP 97\r\na=ptime:0.125\r\na=rtpmap:97 L24/48000/16\r\n";

    fn recv(device: u32, format: Format, enable: bool, legs: &[(Option<&str>, bool)]) -> ActiveReceiver {
        let sdp = if format == Format::Audio { AUDIO_SDP } else { VIDEO_SDP };
        ActiveReceiver {
            receiver_id: format!("r{device}{format:?}"),
            device,
            format,
            conn: ReceiverConn {
                activation: Activation::default(),
                master_enable: enable,
                sender_id: None,
                transport_file: TransportFile { data: Some(sdp.into()), type_: Some("application/sdp".into()) },
                transport_params: legs
                    .iter()
                    .enumerate()
                    .map(|(i, (g, en))| LegParams {
                        destination_port: json!(20000),
                        interface_ip: json!(format!("192.0.2.{}", i + 1)),
                        multicast_ip: g.map(str::to_string),
                        rtp_enabled: *en,
                        source_ip: Some("198.51.100.7".into()),
                    })
                    .collect(),
            },
        }
    }

    #[test]
    fn enabled_video_and_audio_with_legs_are_wanted() {
        let active = vec![
            recv(1, Format::Video, true, &[(Some("239.1.1.1"), true), (Some("239.2.1.1"), true)]),
            recv(2, Format::Video, false, &[(Some("239.1.1.2"), true), (None, true)]),
            recv(1, Format::Audio, true, &[(Some("239.1.2.1"), true), (Some("239.2.2.1"), true)]),
            recv(3, Format::Data, true, &[(Some("239.1.1.3"), true), (None, true)]),
            recv(4, Format::Video, true, &[(Some("239.1.1.4"), false), (Some("239.2.1.4"), true)]),
            recv(5, Format::Video, true, &[(None, true), (None, true)]),
        ];
        let w = desired(&active);
        assert_eq!(
            w.keys().copied().collect::<Vec<_>>(),
            vec![(1, Kind::Video), (1, Kind::Audio), (4, Kind::Video), (5, Kind::Video)]
        );
        let v1 = w[&(1, Kind::Video)].as_ref().unwrap();
        assert!(v1.legs.iter().all(Option::is_some));
        assert!(matches!(&v1.essence, Essence::Video(f) if f.width == 1920));
        let a1 = w[&(1, Kind::Audio)].as_ref().unwrap();
        assert!(matches!(&a1.essence, Essence::Audio(f) if f.channels == 16 && f.bytes == 3));
        let s4 = w[&(4, Kind::Video)].as_ref().unwrap();
        assert!(s4.legs[0].is_none() && s4.legs[1].is_some());
        assert!(w[&(5, Kind::Video)].is_err());
    }

    #[test]
    fn unicast_is_rejected() {
        let w = desired(&[recv(1, Format::Video, true, &[(Some("192.0.2.50"), true), (None, true)])]);
        assert!(w[&(1, Kind::Video)].as_ref().unwrap_err().error.contains("not multicast"));
    }
}
