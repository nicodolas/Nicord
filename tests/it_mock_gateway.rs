//! IT for the mock gateway itself (A2-PR10-04): READY is only sent
//! when the first client frame is an IDENTIFY (op 2). A client that
//! sends anything else first must not receive READY.

mod common;

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::protocol::Message;

use common::mock_gateway::MockGateway;

async fn connect(
    url: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let (ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("connect mock gateway");
    ws
}

async fn read_hello(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    let hello = ws.next().await.expect("hello frame").expect("hello ok");
    assert!(
        hello.to_text().unwrap().contains("\"op\":10"),
        "first frame must be HELLO, got: {hello:?}"
    );
}

#[tokio::test]
async fn no_ready_without_identify() {
    let mock = MockGateway::start().await;
    let mut ws = connect(&mock.ws_url()).await;
    read_hello(&mut ws).await;
    // First client frame is a heartbeat (op 1), not IDENTIFY.
    ws.send(Message::Text(r#"{"op":1,"d":null}"#.into()))
        .await
        .unwrap();
    // No READY within 300ms: the mock must stay silent.
    let got = tokio::time::timeout(std::time::Duration::from_millis(300), ws.next()).await;
    assert!(
        got.is_err(),
        "mock must not send READY without IDENTIFY, got {got:?}"
    );
    ws.close(None).await.ok();
    // The heartbeat was still recorded.
    assert_eq!(mock.received().len(), 1);
    assert!(mock.received()[0].contains("\"op\":1"));
}

#[tokio::test]
async fn ready_after_identify() {
    let mock = MockGateway::start().await;
    let mut ws = connect(&mock.ws_url()).await;
    read_hello(&mut ws).await;
    ws.send(Message::Text(
        r#"{"op":2,"d":{"token":"x","intents":0,"properties":{}}}"#.into(),
    ))
    .await
    .unwrap();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
        .await
        .expect("READY within timeout")
        .expect("ready frame")
        .expect("ready ok");
    let text = ready.to_text().unwrap();
    assert!(text.contains("\"t\":\"READY\""), "ready text: {text}");
    assert!(
        text.contains("\"session_id\":\"mock-session-id\""),
        "ready text: {text}"
    );
    ws.close(None).await.ok();
}

#[tokio::test]
async fn malformed_first_frame_gets_no_ready() {
    let mock = MockGateway::start().await;
    let mut ws = connect(&mock.ws_url()).await;
    read_hello(&mut ws).await;
    // Not JSON at all — cannot be an IDENTIFY.
    ws.send(Message::Text("not json".into())).await.unwrap();
    let got = tokio::time::timeout(std::time::Duration::from_millis(300), ws.next()).await;
    assert!(
        got.is_err(),
        "mock must not send READY for a malformed first frame, got {got:?}"
    );
    ws.close(None).await.ok();
}
