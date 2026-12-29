//! The last word of a program that is taken off its computer.

use crate::{
    LinkError,
    connection::{Answer, answer, connect},
    session::machine,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

/// Tell the Host at `address` (`host:port`) that this session does not come back, which ends it. The Host
/// then counts it as unknown until its next event. This gives up after `wait`, and needs no [`crate::Link`]:
/// one would register the session and take its messages.
pub fn leave(address: &str, client: &str, id: &str, wait: Duration) -> Result<(), LinkError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| LinkError::Local(format!("cannot start the link: {e}")))?;
    let input = json!({
        "hook_event_name": "SessionEnd",
        "session_id": id,
        "machine": machine(),
        "leaves": true,
    });
    let frame = json!({"id": 1, "hook": {"client": client, "input": input}});
    let told = runtime.block_on(async { timeout(wait, tell(address, frame)).await });
    // Looking up a name can go on, and must not hold the program.
    runtime.shutdown_background();
    told.unwrap_or(Err(LinkError::NotConnected))
}

async fn tell(address: &str, frame: Value) -> Result<(), LinkError> {
    let url = format!("ws://{address}/api/link");
    let mut socket = connect(&url, None)
        .await
        .map_err(|_| LinkError::NotConnected)?;
    let lost = |_| LinkError::Lost;
    let frame = Message::text(frame.to_string());
    socket.send(frame).await.map_err(lost)?;
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let mut frame: Value = serde_json::from_str(&text).unwrap_or_default();
        if frame["id"] == 1 {
            let got = Answer {
                status: frame["status"].as_u64().unwrap_or_default() as u16,
                body: frame["body"].take(),
            };
            return answer(Ok(got)).map(drop);
        }
    }
    Err(LinkError::Lost)
}
