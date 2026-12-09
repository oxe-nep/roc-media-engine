//! `GET /api/scope/ws?input=N&mode=luma|ycbcr|rgb`: waveform and
//! vectorscope of ST 2110 input N, at the source frame rate.
//!
//! Server → client per analysed frame:
//! - text `{"t":"s","format":..,"levels":{..},"mode":..}`
//! - binary: tag byte 1 + waveform trace, then tag byte 2 + vectorscope
//!   trace (see `roc_st2110::scope`: w, h, zlib of 4-bit hit levels)
//!
//! Client → server: `{"cmd":"mode","mode":"rgb"}`.

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, WebSocketUpgrade};
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

use roc_st2110::scope::{self, WfmMode};

#[derive(Deserialize)]
pub struct ScopeQuery {
    input: u32,
    mode: Option<WfmMode>,
}

pub async fn scope_ws(ws: WebSocketUpgrade, Query(q): Query<ScopeQuery>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| session(socket, q.input, q.mode.unwrap_or(WfmMode::Luma)))
}

fn tagged(tag: u8, data: &[u8]) -> Message {
    let mut b = Vec::with_capacity(data.len() + 1);
    b.push(tag);
    b.extend_from_slice(data);
    Message::Binary(b.into())
}

async fn session(mut socket: WebSocket, input: u32, mode: WfmMode) {
    let mut viewer = scope::subscribe(input, mode);
    loop {
        tokio::select! {
            f = viewer.rx.recv() => match f {
                Ok(frame) => {
                    let mode = viewer.mode();
                    let meta = json!({"t": "s", "format": frame.format, "levels": frame.levels, "mode": mode});
                    if socket.send(Message::Text(meta.to_string().into())).await.is_err() {
                        break;
                    }
                    // The mode may have changed after this frame was rendered.
                    if let Some(t) = frame.wfm.get(&mode) {
                        if socket.send(tagged(1, t)).await.is_err() {
                            break;
                        }
                    }
                    if socket.send(tagged(2, &frame.vector)).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
            m = socket.recv() => match m {
                Some(Ok(Message::Text(t))) => {
                    let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                    if v["cmd"] == "mode" {
                        if let Ok(m) = serde_json::from_value::<WfmMode>(v["mode"].clone()) {
                            viewer.set_mode(m);
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
}
