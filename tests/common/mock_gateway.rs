//! Mock Discord gateway (WebSocket) for integration tests (Phase 0,
//! plan §3.1).
//!
//! Uses `tokio-tungstenite` (already a main dependency) as the
//! server side: binds `127.0.0.1:0`, accepts one connection, sends
//! HELLO, records the client's IDENTIFY, sends READY, then records
//! every further text message until the client closes. Never touches
//! the real network — loopback only.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::protocol::Message};

/// A scripted mock gateway. Serves a single connection: HELLO →
/// (client IDENTIFY) → READY, then records further client messages.
/// READY is only sent when the first client frame is an IDENTIFY
/// (op 2) — a client that never identifies must not pass a gateway
/// connection test (A2-PR10-04).
pub struct MockGateway {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<String>>>,
}

impl MockGateway {
    /// Bind loopback and start serving in the background. Call from
    /// inside a tokio runtime (`#[tokio::test]`).
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock gateway must bind loopback");
        let addr = listener
            .local_addr()
            .expect("mock gateway must have an address");
        let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&received);
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = accept_async(stream).await else {
                return;
            };
            // HELLO (op 10) with a 45s heartbeat interval.
            let hello = serde_json::json!({
                "op": 10,
                "d": { "heartbeat_interval": 45000 },
            })
            .to_string();
            if ws.send(Message::Text(hello.into())).await.is_err() {
                return;
            }
            let mut sent_ready = false;
            let mut first_frame = true;
            while let Some(msg) = ws.next().await {
                let Ok(Message::Text(text)) = msg else {
                    // Close frame, error, or end of stream: done.
                    break;
                };
                // READY only answers a first-frame IDENTIFY (op 2):
                // a heartbeat, a resume, or any other first frame
                // gets recorded but no READY (A2-PR10-04).
                let is_identify = first_frame && is_identify_frame(&text);
                first_frame = false;
                recorded
                    .lock()
                    .expect("mock gateway log poisoned")
                    .push(text.to_string());
                if is_identify && !sent_ready {
                    sent_ready = true;
                    // READY (op 0, type READY) with a fixed session id.
                    let ready = serde_json::json!({
                        "op": 0,
                        "t": "READY",
                        "s": 1,
                        "d": {
                            "session_id": "mock-session-id",
                            "resume_gateway_url": "wss://gateway.discord.gg",
                        },
                    })
                    .to_string();
                    if ws.send(Message::Text(ready.into())).await.is_err() {
                        break;
                    }
                }
            }
        });
        Self { addr, received }
    }

    /// WebSocket URL for clients, e.g. `ws://127.0.0.1:54321/?v=10&encoding=json`.
    pub fn ws_url(&self) -> String {
        format!("ws://{}/?v=10&encoding=json", self.addr)
    }

    /// All text messages received from the client so far, in order.
    pub fn received(&self) -> Vec<String> {
        self.received
            .lock()
            .expect("mock gateway log poisoned")
            .clone()
    }
}

/// Whether a client frame is an IDENTIFY (op 2). Anything else —
/// a heartbeat, a resume, a malformed frame — is not an identify,
/// so the mock must not answer it with READY (A2-PR10-04).
fn is_identify_frame(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .map(|v| v.get("op").and_then(|op| op.as_u64()) == Some(2))
        .unwrap_or(false)
}
