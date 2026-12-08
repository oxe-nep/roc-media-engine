//! Node clock (`clk01`) from ptp4l via `pmc`: grandmaster id + lock state.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Value};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClockState {
    /// NMOS form: `ec-46-70-ff-fe-0d-01-1f`.
    pub gmid: Option<String>,
    pub locked: bool,
    /// The grandmaster's timeTraceable flag.
    pub traceable: bool,
    /// TAI time of the last change (node `version` follows it).
    pub changed: Option<String>,
}

impl ClockState {
    pub fn json(&self) -> Value {
        json!({
            "name": "clk01",
            "ref_type": "ptp",
            "traceable": self.locked && self.traceable,
            "version": "IEEE1588-2008",
            "gmid": self.gmid.clone().unwrap_or_else(|| "00-00-00-00-00-00-00-00".into()),
            "locked": self.locked,
        })
    }
}

/// `ec4670.fffe.0d011f` → `ec-46-70-ff-fe-0d-01-1f`
pub fn gmid_from_pmc(v: &str) -> Option<String> {
    let hex: String = v.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 16 {
        return None;
    }
    Some(
        hex.as_bytes()
            .chunks(2)
            .map(|c| String::from_utf8_lossy(c).to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("-"),
    )
}

/// What `pmc` says: grandmaster id, whether we are locked, and whether the
/// grandmaster's time is traceable.
#[derive(Clone, Debug, PartialEq)]
pub struct PmcInfo {
    pub gmid: Option<String>,
    pub locked: bool,
    pub traceable: bool,
}

pub fn parse_pmc(text: &str) -> Option<PmcInfo> {
    let mut gm = None;
    let mut state = None;
    let mut traceable = false;
    for l in text.lines() {
        let mut it = l.split_whitespace();
        match (it.next(), it.next()) {
            (Some("grandmasterIdentity"), Some(v)) => gm = gmid_from_pmc(v),
            (Some("portState"), Some(v)) => state = Some(v.to_string()),
            (Some("timeTraceable"), Some(v)) => traceable = v == "1",
            _ => {}
        }
    }
    if gm.is_none() && state.is_none() {
        return None;
    }
    let locked = matches!(state.as_deref(), Some("SLAVE") | Some("CLIENT") | Some("TIME_RECEIVER"));
    Some(PmcInfo { gmid: gm, locked, traceable })
}

async fn query(uds: &str, domain: u8) -> Option<PmcInfo> {
    let out = tokio::process::Command::new("/usr/sbin/pmc")
        .args([
            "-u",
            "-b",
            "0",
            "-d",
            &domain.to_string(),
            "-s",
            uds,
            "GET PARENT_DATA_SET",
            "GET PORT_DATA_SET",
            "GET TIME_PROPERTIES_DATA_SET",
        ])
        .output()
        .await
        .ok()?;
    parse_pmc(&String::from_utf8_lossy(&out.stdout))
}

pub fn spawn_poll(uds: Vec<String>, domain: u8, state: Arc<Mutex<ClockState>>) {
    if uds.is_empty() {
        return;
    }
    tokio::spawn(async move {
        loop {
            let mut got = None;
            for s in &uds {
                if let Some(r) = query(s, domain).await {
                    // Prefer a locked leg; otherwise remember the first answer.
                    let locked = r.locked;
                    if got.is_none() || locked {
                        got = Some(r);
                    }
                    if locked {
                        break;
                    }
                }
            }
            let PmcInfo { gmid, locked, traceable } = got.unwrap_or(PmcInfo { gmid: None, locked: false, traceable: false });
            {
                let mut st = state.lock();
                if st.gmid != gmid || st.locked != locked || st.traceable != traceable {
                    tracing::info!(gmid = ?gmid, locked, traceable, "NMOS node clock changed");
                    st.gmid = gmid;
                    st.locked = locked;
                    st.traceable = traceable;
                    st.changed = Some(crate::tai::now_str());
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pmc_output() {
        let out = "sending: GET PARENT_DATA_SET\n\tb83fd2.fffe.2a02c8-1 seq 0 RESPONSE MANAGEMENT PARENT_DATA_SET\n\
\t\tgrandmasterIdentity                   ec4670.fffe.0d011f\n\t\tportState               SLAVE\n\t\ttimeTraceable         1\n";
        assert_eq!(
            parse_pmc(out),
            Some(PmcInfo { gmid: Some("ec-46-70-ff-fe-0d-01-1f".into()), locked: true, traceable: true })
        );
        assert_eq!(parse_pmc("sending: GET PORT_DATA_SET\n"), None);
        assert_eq!(gmid_from_pmc("bad"), None);
    }
}
