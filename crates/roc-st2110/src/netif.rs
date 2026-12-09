//! Kernel network interfaces (Linux `/sys/class/net`), for the stats page
//! next to the DPDK ports. The mlx5 ports appear here too (bifurcated
//! driver): their kernel counters only cover kernel traffic (PTP, IGMP,
//! management), not what DPDK steers to its queues.

use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;

#[derive(Clone, Debug, Default, Serialize)]
pub struct HostInterface {
    pub name: String,
    /// PCI address of the device, when it is one (matches a DPDK port).
    pub pci: Option<String>,
    pub mac: String,
    pub operstate: String,
    /// Mb/s; `None` when down or virtual.
    pub speed_mbps: Option<u32>,
    pub mtu: u32,
    pub addresses: Vec<String>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_dropped: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
}

fn read(dir: &Path, f: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(f)).ok().map(|s| s.trim().to_string())
}

fn num(dir: &Path, f: &str) -> u64 {
    read(dir, f).and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// Addresses per interface from `ip -j addr`, cached: they rarely change.
fn addresses() -> std::collections::HashMap<String, Vec<String>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, std::collections::HashMap<String, Vec<String>>)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let mut c = cache.lock();
    if let Some((at, m)) = c.as_ref() {
        if at.elapsed() < Duration::from_secs(30) {
            return m.clone();
        }
    }
    let mut m = std::collections::HashMap::new();
    if let Ok(out) = std::process::Command::new("ip").args(["-j", "addr"]).output() {
        if let Ok(serde_json::Value::Array(ifs)) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
            for i in ifs {
                let Some(name) = i["ifname"].as_str() else { continue };
                let addrs = i["addr_info"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter(|x| x["scope"].as_str() != Some("link"))
                            .filter_map(|x| Some(format!("{}/{}", x["local"].as_str()?, x["prefixlen"].as_u64()?)))
                            .collect()
                    })
                    .unwrap_or_default();
                m.insert(name.to_string(), addrs);
            }
        }
    }
    *c = Some((Instant::now(), m.clone()));
    m
}

/// Physical and bond/VLAN interfaces; loopback, bridges and container
/// veths are left out.
pub fn host_interfaces() -> Vec<HostInterface> {
    let Ok(rd) = std::fs::read_dir("/sys/class/net") else { return Vec::new() };
    let addrs = addresses();
    let mut out: Vec<HostInterface> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name == "lo"
                || ["veth", "cni", "flannel", "docker", "br-", "virbr", "cali", "vxlan", "tun", "tap"]
                    .iter()
                    .any(|p| name.starts_with(p))
            {
                return None;
            }
            let dir = e.path();
            let pci = std::fs::read_link(dir.join("device"))
                .ok()
                .and_then(|l| l.file_name().map(|f| f.to_string_lossy().to_string()))
                .filter(|p| p.contains(':'));
            let st = dir.join("statistics");
            let up = read(&dir, "operstate").unwrap_or_default();
            Some(HostInterface {
                pci,
                mac: read(&dir, "address").unwrap_or_default(),
                speed_mbps: read(&dir, "speed").and_then(|s| s.parse::<i64>().ok()).filter(|&s| s > 0).map(|s| s as u32),
                mtu: num(&dir, "mtu") as u32,
                addresses: addrs.get(&name).cloned().unwrap_or_default(),
                rx_bytes: num(&st, "rx_bytes"),
                tx_bytes: num(&st, "tx_bytes"),
                rx_packets: num(&st, "rx_packets"),
                tx_packets: num(&st, "tx_packets"),
                rx_dropped: num(&st, "rx_dropped"),
                rx_errors: num(&st, "rx_errors"),
                tx_errors: num(&st, "tx_errors"),
                operstate: up,
                name,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}
