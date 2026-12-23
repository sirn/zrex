use std::time::Duration;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::rex::control::{CallTimeout, Control, PendingCall, parse_data_ticket};
use crate::rex::data;
use crate::rex::{BlockRef, format_timeout};
use crate::session::{self, MAX_BLOB_BYTES};

use super::replies::Theme;

const DATA_REF: &str = "terminal";

pub(super) struct InflightCall {
    pub(super) method: &'static str,
    pub(super) timeout: Duration,
    pub(super) pending: PendingCall,
    pub(super) deadline: tokio::time::Instant,
}

pub(super) async fn finish_inflight(inflight: &mut Option<InflightCall>) -> Result<Value> {
    let Some(call) = inflight.as_mut() else {
        return std::future::pending().await;
    };
    let method = call.method;
    let timeout = call.timeout;
    let outcome = tokio::time::timeout_at(call.deadline, call.pending.wait_pending()).await;
    *inflight = None;
    match outcome {
        Ok(received) => received,
        Err(_) => Err(anyhow::Error::new(CallTimeout(format!(
            "the server did not answer {method} within {}",
            format_timeout(timeout)
        )))),
    }
}

pub(super) fn start_take(ctrl: &mut Control, block: BlockRef<'_>) -> Result<PendingCall> {
    ctrl.start_call_guarded(
        "session.own_block",
        json!({
            "session_id": block.session_id,
            "block_ids": [block.block_id],
            "mode": "take",
        }),
    )
}

fn start_set_theme(ctrl: &mut Control, block: BlockRef<'_>, theme: &Theme) -> Result<PendingCall> {
    ctrl.start_call_guarded(
        "com.superlogical.terminal.set_theme",
        json!({
            "session_id": block.session_id,
            "block_id": block.block_id,
            "args": theme.to_json(),
        }),
    )
}

fn start_resize(
    ctrl: &mut Control,
    block: BlockRef<'_>,
    cols: u16,
    rows: u16,
) -> Result<PendingCall> {
    ctrl.start_call_guarded(
        "com.superlogical.terminal.resize",
        json!({
            "session_id": block.session_id,
            "block_id": block.block_id,
            "args": {"columns": cols, "rows": rows},
        }),
    )
}

/// Which part of the block's state to publish. A client publishes what it
/// changed while it holds the block, or both when it takes it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Push {
    Size,
    Theme,
    Both,
}

impl Push {
    fn size(self) -> bool {
        matches!(self, Self::Size | Self::Both)
    }

    fn theme(self) -> bool {
        matches!(self, Self::Theme | Self::Both)
    }
}

pub(super) async fn publish(
    ctrl: &mut Control,
    block: BlockRef<'_>,
    size: (u16, u16),
    theme: &Theme,
    push: Push,
) -> Result<()> {
    let theme_call = (push.theme() && !theme.is_empty())
        .then(|| start_set_theme(ctrl, block, theme))
        .transpose()?;
    let size_call = push
        .size()
        .then(|| start_resize(ctrl, block, size.0, size.1))
        .transpose()?;
    if let Some(call) = theme_call {
        call.finish().await?;
    }
    if let Some(call) = size_call {
        call.finish().await?;
    }
    Ok(())
}

/// `extra_palette` is omitted so the server's 256-color table does not
/// overwrite the host terminal's color theme via OSC 4.
pub(super) async fn format_vt(ctrl: &mut Control, block: BlockRef<'_>) -> Result<Vec<u8>> {
    let reply = ctrl
        .call(
            "com.superlogical.terminal.format",
            json!({
                "session_id": block.session_id,
                "block_id": block.block_id,
                "args": {
                    "format": "vt",
                    "trim": false,
                    "extra_cursor": true,
                    "extra_style": true,
                    "extra_modes": true,
                    "extra_scrolling_region": true,
                    "extra_tabstops": true,
                    "extra_keyboard": true,
                    "extra_kitty_keyboard": true,
                    "extra_charsets": true,
                    "extra_hyperlink": true,
                    "extra_protection": true,
                    "extra_pwd": true,
                    "max_bytes": MAX_BLOB_BYTES,
                },
            }),
        )
        .await?;
    let content = reply
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let Some(id) = reply.get("id").and_then(Value::as_i64) else {
        return Ok(content.into_bytes());
    };
    session::read_blob(
        ctrl,
        block,
        "com.superlogical.terminal.blob_read",
        json!(id),
        content.into_bytes(),
    )
    .await
}

pub(super) async fn clipboard(ctrl: &mut Control, block: BlockRef<'_>, id: i64) -> Result<String> {
    let raw = session::read_blob(
        ctrl,
        block,
        "com.superlogical.terminal.clipboard_read",
        json!(id),
        Vec::new(),
    )
    .await?;
    String::from_utf8(raw).map_err(|err| anyhow!("clipboard_read returned invalid UTF-8: {err}"))
}

pub(super) fn start_ticket(ctrl: &mut Control, block: BlockRef<'_>) -> Result<PendingCall> {
    ctrl.start_data_connect(block, DATA_REF, data::SUBPROTOCOL)
}

pub(super) fn parse_ticket(reply: &Value) -> Result<String> {
    parse_data_ticket(reply)
}

pub(super) async fn ticket(ctrl: &mut Control, block: BlockRef<'_>) -> Result<String> {
    ctrl.data_connect(block, DATA_REF, data::SUBPROTOCOL).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;

    use crate::rex::BlockRef;
    use crate::rex::control::{CALL_TIME, CallTimeout, Control};
    use crate::rex::test_support::{accept_ws, bind_tcp, handshake_control};

    use super::super::transient;
    use super::{InflightCall, finish_inflight};
    use crate::session::terminal::read_blob_with_limits;

    #[tokio::test]
    async fn read_chunks_enforces_deadline_size_cap_and_progress() {
        let (listener, address) = bind_tcp().await;

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = accept_ws(stream).await;
                    let _ = handshake_control(&mut ws, None).await;

                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = req["id"].as_str().unwrap();
                        let blob_id = req["payload"]["args"]["id"].as_i64().unwrap();
                        let payload = match blob_id {
                            1 => json!({"data": "123456", "eof": false}),
                            2 => json!({"data": "", "eof": false}),
                            3 => {
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                json!({"data": "late", "eof": true})
                            }
                            _ => json!({"data": "ok", "eof": true}),
                        };
                        let _ = ws
                            .send(Message::Text(
                                json!({"type": "response", "id": id, "payload": payload})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                });
            }
        });

        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let block = BlockRef::new("session:1", "block:1");

        // 1. Size cap exceeded.
        let err = read_blob_with_limits(
            &mut ctrl,
            block,
            "com.superlogical.terminal.blob_read",
            json!(1),
            Vec::new(),
            tokio::time::Instant::now() + Duration::from_secs(2),
            10,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("maximum size"));

        // 2. Empty non-EOF chunk fails instead of looping forever.
        let err = read_blob_with_limits(
            &mut ctrl,
            block,
            "com.superlogical.terminal.blob_read",
            json!(2),
            Vec::new(),
            tokio::time::Instant::now() + Duration::from_secs(2),
            1024,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("empty chunk"));

        // 3. Wedged server hits deadline with CallTimeout, which transient() recognizes.
        let err = read_blob_with_limits(
            &mut ctrl,
            block,
            "com.superlogical.terminal.blob_read",
            json!(3),
            Vec::new(),
            tokio::time::Instant::now() + Duration::from_millis(40),
            1024,
        )
        .await
        .unwrap_err();
        assert!(err.downcast_ref::<CallTimeout>().is_some());
        assert!(transient(&ctrl, &err));
    }

    #[tokio::test]
    async fn finish_write_times_out_with_call_timeout_and_clears_inflight() {
        let (_tx, rx) = tokio::sync::oneshot::channel::<anyhow::Result<Value>>();
        let mut inflight = Some(InflightCall {
            method: "com.superlogical.terminal.write",
            timeout: CALL_TIME,
            pending: crate::rex::control::PendingCall::from_receiver(
                "com.superlogical.terminal.write",
                rx,
            ),
            deadline: tokio::time::Instant::now() + Duration::from_millis(30),
        });
        let err = finish_inflight(&mut inflight).await.unwrap_err();
        assert!(inflight.is_none());
        assert!(err.downcast_ref::<CallTimeout>().is_some());
    }

    #[tokio::test]
    async fn finish_inflight_times_out_with_call_timeout_and_clears_inflight() {
        let (_tx, rx) = tokio::sync::oneshot::channel();
        let mut inflight = Some(InflightCall {
            method: "server.version",
            timeout: Duration::from_millis(20),
            pending: crate::rex::control::PendingCall::from_receiver("server.version", rx),
            deadline: tokio::time::Instant::now() + Duration::from_millis(20),
        });
        let err = finish_inflight(&mut inflight).await.unwrap_err();
        assert!(inflight.is_none());
        assert!(err.downcast_ref::<CallTimeout>().is_some());
    }
}
