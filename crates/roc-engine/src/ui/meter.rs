//! `GET /api/meter/ws?input=N`: the audio monitor of ST 2110 input N.
//!
//! Server → client, 25/s: `{"t":"m", ...}` (see `roc_st2110::monitor::Frame`).
//! Client → server:
//! - `{"cmd":"program","layout":"stereo"|"mono"|"5.1","first":0}` (shared)
//! - `{"cmd":"start"}` / `{"cmd":"stop"}` / `{"cmd":"reset"}` (shared)
//! - `{"cmd":"gonio","first":2}` (this viewer's goniometer pair)

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, WebSocketUpgrade};
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;

use roc_st2110::monitor::{self, Layout, Program};

#[derive(Deserialize)]
pub struct MeterQuery {
    input: u32,
}

pub async fn meter_ws(ws: WebSocketUpgrade, Query(q): Query<MeterQuery>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| session(socket, q.input))
}

async fn session(mut socket: WebSocket, input: u32) {
    let (mon, mut rx) = monitor::subscribe(input);
    let mut gonio_first = mon.program().first & !1;
    loop {
        tokio::select! {
            f = rx.recv() => match f {
                Ok(frame) => {
                    if socket.send(Message::Text(frame.to_json(gonio_first).into())).await.is_err() {
                        break;
                    }
                }
                // A slow viewer skips frames.
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
            m = socket.recv() => match m {
                Some(Ok(Message::Text(t))) => {
                    let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                    let first = v["first"].as_u64().map(|x| x as usize);
                    match v["cmd"].as_str() {
                        Some("program") => {
                            let layout = serde_json::from_value::<Layout>(v["layout"].clone()).unwrap_or(Layout::Stereo);
                            mon.set_program(Program { layout, first: first.unwrap_or(0) });
                        }
                        Some("start") => mon.set_running(true),
                        Some("stop") => mon.set_running(false),
                        Some("reset") => mon.reset(),
                        Some("gonio") => gonio_first = first.unwrap_or(0).min(14),
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
}
