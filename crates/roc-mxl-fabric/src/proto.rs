//! Control connection between a sender and a receiver: one JSON line each
//! way over TCP, one request per connection.
//!
//! - `{"op":"target","flow_def":"<flow definition JSON>","renew":false}` →
//!   `{"ok":true,"flow":"<id>","target_info":"<…>"}`: the receiver makes the
//!   flow and a target for it (or answers with the one it has; `renew`
//!   replaces it, after the sender lost its link).
//! - `{"op":"status"}` → `{"ok":true,"flows":[…]}`.
//! - Errors: `{"ok":false,"error":"…"}`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

/// Longest line either side accepts (flow definitions are a few KB).
pub const MAX_LINE: u64 = 256 * 1024;

/// Send `request` to the receiver at `addr` (`host:port`) and return its
/// answer (`ok` checked).
pub fn call(addr: &str, request: &Value, timeout: Duration) -> Result<Value> {
    let sa = addr.to_socket_addrs()?.next().ok_or_else(|| anyhow!("{addr}: no address"))?;
    let mut s = TcpStream::connect_timeout(&sa, timeout).map_err(|e| anyhow!("receiver {addr}: {e}"))?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    let mut line = request.to_string();
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut answer = String::new();
    BufReader::new(s.take(MAX_LINE)).read_line(&mut answer)?;
    let v: Value = serde_json::from_str(answer.trim()).map_err(|e| anyhow!("receiver {addr}: bad answer ({e})"))?;
    if v["ok"].as_bool() != Some(true) {
        bail!("receiver {addr}: {}", v["error"].as_str().unwrap_or("refused"));
    }
    Ok(v)
}

/// Ask the receiver at `addr` for a target for the flow `flow_def`; returns
/// the target info to connect with.
pub fn request_target(addr: &str, flow_def: &str, renew: bool) -> Result<String> {
    // Making a flow and a target takes a moment; allow for a slow first one.
    let v = call(addr, &json!({ "op": "target", "flow_def": flow_def, "renew": renew }), Duration::from_secs(10))?;
    v["target_info"].as_str().map(str::to_string).ok_or_else(|| anyhow!("receiver {addr}: no target info"))
}
