//! Keeps the receive path in step with NMOS: every enabled video receiver
//! with a routed leg becomes a stream; a changed route restarts it, a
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
use crate::format::parse_sdp;
use crate::rx::{self, FrameSink, LegSpec, Rx, RxConfig, StreamSpec, StreamStatus};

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
    running: Mutex<BTreeMap<u32, Running>>,
    failed: Mutex<BTreeMap<u32, Failed>>,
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

/// What NMOS says should be running: device → spec (or why it can't run).
fn desired(active: &[ActiveReceiver]) -> BTreeMap<u32, Result<StreamSpec, Failed>> {
    let mut out = BTreeMap::new();
    for r in active {
        if r.format != Format::Video || !r.conn.master_enable {
            continue;
        }
        let fail = |error: String| Failed { receiver_id: r.receiver_id.clone(), error };
        let spec = (|| {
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
                    .ok_or_else(|| format!("leg {i}: bad destination_port {}", lp.destination_port))?
                    as u16;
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
            let sdp = r.conn.transport_file.data.as_deref().ok_or("no SDP (transport_file) staged")?;
            let format = parse_sdp(sdp)?;
            Ok(StreamSpec { device: r.device, receiver_id: r.receiver_id.clone(), legs, format })
        })();
        out.insert(r.device, spec.map_err(fail));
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

    fn make_sink(&self, spec: &StreamSpec) -> Result<Box<dyn FrameSink>, String> {
        #[cfg(feature = "gst")]
        {
            let snap = self.snapshot_dir.as_ref().map(|d| d.join(format!("rx{}.jpg", spec.device)));
            crate::gst_sink::GstSink::new(spec.device, &spec.format, snap.as_deref())
                .map(|s| Box::new(s) as Box<dyn FrameSink>)
                .map_err(|e| format!("{e:#}"))
        }
        #[cfg(not(feature = "gst"))]
        {
            let _ = (spec, &self.snapshot_dir);
            Ok(Box::new(rx::NullSink))
        }
    }

    /// Bring running streams in line with NMOS. Blocking.
    fn reconcile(&self, active: &[ActiveReceiver]) {
        let want = desired(active);
        let Some(rx) = &self.rx else {
            let mut failed = self.failed.lock();
            failed.clear();
            for (dev, w) in want {
                let receiver_id = match &w {
                    Ok(s) => s.receiver_id.clone(),
                    Err(f) => f.receiver_id.clone(),
                };
                let error = self.init_error.clone().unwrap_or_default();
                failed.insert(dev, Failed { receiver_id, error });
            }
            return;
        };

        let mut running = self.running.lock();
        let mut failed = self.failed.lock();
        failed.retain(|dev, _| want.contains_key(dev));

        // Stop what is no longer wanted or has changed.
        let stale: Vec<u32> = running
            .iter()
            .filter(|(dev, r)| !matches!(want.get(dev), Some(Ok(s)) if *s == r.spec))
            .map(|(dev, _)| *dev)
            .collect();
        for dev in stale {
            rx.stop_stream(dev);
            running.remove(&dev);
        }

        for (dev, w) in want {
            match w {
                Err(f) => {
                    if failed.get(&dev).map(|x| &x.error) != Some(&f.error) {
                        tracing::warn!(device = dev, error = %f.error, "ST 2110: receiver not started");
                    }
                    failed.insert(dev, f);
                }
                Ok(spec) if running.contains_key(&dev) => {
                    let _ = spec;
                }
                Ok(spec) => {
                    let status = Arc::new(Mutex::new(StreamStatus::default()));
                    let started = self
                        .make_sink(&spec)
                        .and_then(|sink| rx.start_stream(spec.clone(), sink, status.clone()));
                    match started {
                        Ok(()) => {
                            failed.remove(&dev);
                            running.insert(dev, Running { spec, status });
                        }
                        Err(error) => {
                            tracing::error!(device = dev, %error, "ST 2110: receiver start failed");
                            failed.insert(dev, Failed { receiver_id: spec.receiver_id, error });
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
            .map(|(dev, r)| {
                json!({
                    "device": dev,
                    "receiver_id": r.spec.receiver_id,
                    "format": r.spec.format.describe(),
                    "legs": r.spec.legs,
                    "inter_channel": format!("st2110-rx{dev}"),
                    "snapshot": self.snapshot_dir.as_ref().map(|_| format!("/hls/st2110/rx{dev}.jpg")),
                    "status": *r.status.lock(),
                })
            })
            .collect();
        json!({
            "rx": self.rx.as_ref().map(|r| serde_json::to_value(&*r.status.lock()).unwrap_or(Value::Null)),
            "init_error": self.init_error,
            "streams": streams,
            "failed": *failed,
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

    const SDP: &str = "v=0\r\nm=video 20000 RTP/AVP 96\r\na=fmtp:96 width=1920; height=1080; exactframerate=50; sampling=YCbCr-4:2:2; depth=10\r\n";

    fn recv(device: u32, format: Format, enable: bool, legs: &[(Option<&str>, bool)]) -> ActiveReceiver {
        ActiveReceiver {
            receiver_id: format!("r{device}"),
            device,
            format,
            conn: ReceiverConn {
                activation: Activation::default(),
                master_enable: enable,
                sender_id: None,
                transport_file: TransportFile { data: Some(SDP.into()), type_: Some("application/sdp".into()) },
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
    fn only_enabled_video_with_legs_is_wanted() {
        let active = vec![
            recv(1, Format::Video, true, &[(Some("239.1.1.1"), true), (Some("239.2.1.1"), true)]),
            recv(2, Format::Video, false, &[(Some("239.1.1.2"), true), (None, true)]),
            recv(3, Format::Audio, true, &[(Some("239.1.1.3"), true), (None, true)]),
            recv(4, Format::Video, true, &[(Some("239.1.1.4"), false), (Some("239.2.1.4"), true)]),
            recv(5, Format::Video, true, &[(None, true), (None, true)]),
        ];
        let w = desired(&active);
        assert_eq!(w.keys().copied().collect::<Vec<_>>(), vec![1, 4, 5]);
        let s1 = w[&1].as_ref().unwrap();
        assert!(s1.legs.iter().all(Option::is_some));
        assert_eq!(s1.legs[1].as_ref().unwrap().group, "239.2.1.1".parse::<Ipv4Addr>().unwrap());
        assert_eq!(s1.format.width, 1920);
        let s4 = w[&4].as_ref().unwrap();
        assert!(s4.legs[0].is_none() && s4.legs[1].is_some());
        assert!(w[&5].is_err());
    }

    #[test]
    fn unicast_is_rejected() {
        let w = desired(&[recv(1, Format::Video, true, &[(Some("192.0.2.50"), true), (None, true)])]);
        assert!(w[&1].as_ref().unwrap_err().error.contains("not multicast"));
    }
}
