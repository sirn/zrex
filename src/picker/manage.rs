use anyhow::{Result, anyhow};
use tokio::time::{Duration, Instant, timeout_at};

use super::app::{App, Feedback};
use super::model::ManageTarget;
use super::screen::Screen;
use super::{DiscoveryOutcome, ServerDiscovery, discover_with_control, format_prefixed_error};
use crate::config::{DISCOVERY_TIME, Server};
use crate::rex::{control::Control, proto::ApiError};
use crate::session;
use crate::text::clean_one_line;

pub(super) async fn run_manage_op(
    screen: &mut Screen,
    state: &mut App,
    outcome: &mut DiscoveryOutcome,
    op: ManageOp,
) -> Result<()> {
    let busy = op.busy_message();
    let ok_msg = op.ok_message();
    let err_prefix = op.err_prefix();
    let server_index = op.target().server_index;
    state.set_busy(&busy);
    screen.draw(state)?;
    let applied = apply_manage(
        &outcome.servers[server_index],
        op,
        Instant::now() + DISCOVERY_TIME,
        DISCOVERY_TIME,
    )
    .await;
    let feedback = finish_manage(outcome, server_index, applied, ok_msg, &err_prefix);
    state.clear_busy();
    state.refresh(outcome.choices.clone(), outcome.sessions.clone(), feedback);
    screen.drain_input()?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ManageOp {
    Rename { target: ManageTarget, label: String },
    Kill { target: ManageTarget },
}

impl ManageOp {
    fn target(&self) -> &ManageTarget {
        match self {
            Self::Rename { target, .. } | Self::Kill { target } => target,
        }
    }

    fn busy_message(&self) -> String {
        match self {
            Self::Rename { target, .. } => format!("Renaming {}…", target.kind_name()),
            Self::Kill { target } => target.kill_progress_message(),
        }
    }

    fn ok_message(&self) -> String {
        match self {
            Self::Rename { target, label } => {
                let kind = target.kind_name();
                if label.is_empty() {
                    format!("Reset {kind} name to default")
                } else {
                    format!("Renamed {kind} to {}", clean_one_line(label))
                }
            }
            Self::Kill { target } => target.kill_done_message(),
        }
    }

    fn err_prefix(&self) -> String {
        match self {
            Self::Rename { target, .. } => format!("Rename {} failed", target.kind_name()),
            Self::Kill { target } => format!("Kill {} failed", target.kind_name()),
        }
    }
}

struct ManageOutcome {
    result: Result<()>,
    refreshed: Option<Result<ServerDiscovery>>,
}

fn should_refresh(result: &Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(error) => error
            .downcast_ref::<ApiError>()
            .is_some_and(|api| api.is_not_found() || api.is_conflict()),
    }
}

async fn apply_manage(
    server: &Server,
    op: ManageOp,
    op_deadline: Instant,
    refresh_timeout: Duration,
) -> ManageOutcome {
    let mut ctrl = match timeout_at(op_deadline, Control::connect(&server.address, None)).await {
        Ok(Ok((ctrl, _events))) => ctrl,
        Ok(Err(error)) => {
            return ManageOutcome {
                result: Err(error),
                refreshed: None,
            };
        }
        Err(_) => {
            return ManageOutcome {
                result: Err(anyhow!("operation timed out")),
                refreshed: None,
            };
        }
    };

    let result = timeout_at(op_deadline, async {
        session::attach(&mut ctrl, &op.target().session_id).await?;
        match &op {
            ManageOp::Rename { target, label } => target.rename(&mut ctrl, label).await,
            ManageOp::Kill { target } => target.kill(&mut ctrl).await,
        }
    })
    .await
    .map_err(|_| anyhow!("operation timed out"))
    .and_then(|inner| inner);

    let refreshed = if should_refresh(&result) {
        Some(discover_with_control(&mut ctrl, server, Instant::now() + refresh_timeout).await)
    } else {
        None
    };

    ManageOutcome { result, refreshed }
}

fn finish_manage(
    outcome: &mut DiscoveryOutcome,
    server_index: usize,
    applied: ManageOutcome,
    ok_message: String,
    err_prefix: &str,
) -> Feedback {
    let mut refresh_note = None;
    if let Some(refreshed) = applied.refreshed {
        match refreshed {
            Ok(discovery) => {
                if let Some(warning) = outcome.replace_server(server_index, discovery) {
                    refresh_note = Some(warning);
                }
            }
            Err(error) => {
                refresh_note = Some(format_prefixed_error("refresh failed", &error));
            }
        }
    }
    match applied.result {
        Ok(()) => {
            let text = match refresh_note {
                Some(note) => format!("{ok_message} ({note})"),
                None => ok_message,
            };
            Feedback {
                text,
                is_error: false,
            }
        }
        Err(error) => Feedback {
            text: format_prefixed_error(err_prefix, &error),
            is_error: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picker::model::{ManageScope, SessionChoice, test_target};
    use futures_util::StreamExt;
    use serde_json::{Value, json};

    #[tokio::test]
    async fn apply_manage_renames_and_kills_and_refreshes_server_in_place() {
        use std::sync::{Arc, Mutex};

        use futures_util::SinkExt;
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        #[derive(Clone)]
        struct FakeState {
            session_label: String,
            window_label: String,
            block_label: String,
            has_block2: bool,
            has_window: bool,
            has_session: bool,
            calls: Vec<String>,
        }

        let state = Arc::new(Mutex::new(FakeState {
            session_label: "work".to_owned(),
            window_label: "dev".to_owned(),
            block_label: "editor".to_owned(),
            has_block2: true,
            has_window: true,
            has_session: true,
            calls: Vec::new(),
        }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_state = Arc::clone(&state);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = Arc::clone(&server_state);
                tokio::spawn(async move {
                    #[allow(
                        clippy::result_large_err,
                        reason = "tungstenite fixes the callback error type"
                    )]
                    let mut ws = accept_hdr_async(stream, |req: &Request, mut res: Response| {
                        if let Some(proto) = req.headers().get("Sec-WebSocket-Protocol") {
                            res.headers_mut()
                                .insert("Sec-WebSocket-Protocol", proto.clone());
                        }
                        Ok(res)
                    })
                    .await
                    .unwrap();

                    let _ = ws.next().await;
                    ws.send(Message::text(
                        json!({"type": "welcome", "api_revision": crate::rex::proto::API_REVISION})
                            .to_string(),
                    ))
                    .await
                    .unwrap();

                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = req["id"].as_str().unwrap();
                        let method = req["method"].as_str().unwrap();
                        let payload = {
                            let mut s = st.lock().unwrap();
                            s.calls.push(method.to_owned());
                            match method {
                                "session.attach" => json!({"session_id": "session:1"}),
                                "session.set_label" => {
                                    s.session_label =
                                        req["payload"]["label"].as_str().unwrap().to_owned();
                                    json!({"revision": 1})
                                }
                                "session.set_window_label" => {
                                    s.window_label =
                                        req["payload"]["label"].as_str().unwrap().to_owned();
                                    json!({"revision": 2})
                                }
                                "session.set_block_label" => {
                                    s.block_label =
                                        req["payload"]["label"].as_str().unwrap().to_owned();
                                    json!({"revision": 3})
                                }
                                "block.close" => {
                                    assert_eq!(req["payload"]["block_id"], "block:2");
                                    s.has_block2 = false;
                                    json!({"block_id": "block:2", "revision": 4})
                                }
                                "session.close_window" => {
                                    assert_eq!(req["payload"]["window_id"], "window:1");
                                    s.has_window = false;
                                    json!({"revision": 5})
                                }
                                "session.destroy" => {
                                    assert_eq!(req["payload"]["session_id"], "session:1");
                                    s.has_session = false;
                                    json!({})
                                }
                                "session.attach_all" => {
                                    if s.has_session {
                                        json!({"sessions": [{"session_id": "session:1", "label": s.session_label}]})
                                    } else {
                                        json!({"sessions": []})
                                    }
                                }
                                "session.view" => {
                                    if s.has_window {
                                        let mut blocks = vec![
                                            json!({"block_id": "block:1", "label": s.block_label}),
                                        ];
                                        if s.has_block2 {
                                            blocks.push(
                                                json!({"block_id": "block:2", "label": "shell"}),
                                            );
                                        }
                                        json!({
                                            "active_window_id": "window:1",
                                            "windows": [{
                                                "window_id": "window:1",
                                                "label": s.window_label,
                                                "focused_block_id": "block:1",
                                                "layers": [{"blocks": blocks}]
                                            }]
                                        })
                                    } else {
                                        json!({"windows": []})
                                    }
                                }
                                "com.superlogical.terminal.title" => json!({"title": ""}),
                                "com.superlogical.terminal.program_status" => {
                                    json!({"records": []})
                                }
                                "com.superlogical.terminal.process" => {
                                    json!({"foreground": null, "child": null})
                                }
                                other => panic!("unexpected method {other}"),
                            }
                        };
                        ws.send(Message::text(
                            json!({"type": "response", "id": id, "seq": 0, "payload": payload})
                                .to_string(),
                        ))
                        .await
                        .unwrap();
                    }
                });
            }
        });

        let server = Server {
            name: "office".to_owned(),
            address: format!("http://{addr}").parse().unwrap(),
        };
        let other_server = Server {
            name: "other".to_owned(),
            address: "http://127.0.0.1:1".parse().unwrap(),
        };
        let (mut ctrl, _events) = Control::connect(&server.address, None).await.unwrap();
        let initial = discover_with_control(&mut ctrl, &server, Instant::now() + DISCOVERY_TIME)
            .await
            .unwrap();
        let mut outcome = DiscoveryOutcome {
            server_slots: vec![1, 2],
            servers: vec![
                Server {
                    name: server.name.clone(),
                    address: format!("http://{addr}").parse().unwrap(),
                },
                other_server,
            ],
            sessions: vec![
                SessionChoice {
                    server_index: 0,
                    server_name: "office".to_owned(),
                    session_id: "session:1".to_owned(),
                    label: "work".to_owned(),
                },
                SessionChoice {
                    server_index: 1,
                    server_name: "other".to_owned(),
                    session_id: "session:other".to_owned(),
                    label: "keep".to_owned(),
                },
            ],
            choices: {
                let mut c = initial.targets;
                c.push(test_target(
                    1,
                    1,
                    "[other] keep / 1 zsh",
                    "session:other",
                    "block:other",
                ));
                c
            },
            forwards: Vec::new(),
            warnings: Vec::new(),
            attempted_any: true,
        };

        // 1. Rename session.
        let applied = apply_manage(
            &outcome.servers[0],
            ManageOp::Rename {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Session,
                },
                label: "core".to_owned(),
            },
            Instant::now() + DISCOVERY_TIME,
            DISCOVERY_TIME,
        )
        .await;
        let fb = finish_manage(
            &mut outcome,
            0,
            applied,
            "Renamed session".to_owned(),
            "Rename failed",
        );
        assert!(!fb.is_error);
        assert_eq!(outcome.sessions[0].label, "core");
        // Other server's session and target remain intact with valid session_index.
        assert_eq!(outcome.sessions[1].label, "keep");
        let other_target = outcome
            .choices
            .iter()
            .find(|t| t.server_index == 1)
            .unwrap();
        assert_eq!(other_target.session_index, 1);

        // 2. Rename window.
        let applied = apply_manage(
            &outcome.servers[0],
            ManageOp::Rename {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Window("window:1".to_owned()),
                },
                label: "api".to_owned(),
            },
            Instant::now() + DISCOVERY_TIME,
            DISCOVERY_TIME,
        )
        .await;
        let fb = finish_manage(
            &mut outcome,
            0,
            applied,
            "Renamed window".to_owned(),
            "Rename failed",
        );
        assert!(!fb.is_error);
        assert_eq!(outcome.choices[0].window_label.as_deref(), Some("api"));

        // 3. Rename block.
        let applied = apply_manage(
            &outcome.servers[0],
            ManageOp::Rename {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Block("block:1".to_owned()),
                },
                label: "tests".to_owned(),
            },
            Instant::now() + DISCOVERY_TIME,
            DISCOVERY_TIME,
        )
        .await;
        let fb = finish_manage(
            &mut outcome,
            0,
            applied,
            "Renamed block".to_owned(),
            "Rename failed",
        );
        assert!(!fb.is_error);
        assert_eq!(outcome.choices[0].block_label.as_deref(), Some("tests"));
        assert_eq!(outcome.choices[0].label, "[office] core / 1.1 api / tests");

        // 4. Kill block:2 -> window now has 1 block.
        let applied = apply_manage(
            &outcome.servers[0],
            ManageOp::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Block("block:2".to_owned()),
                },
            },
            Instant::now() + DISCOVERY_TIME,
            DISCOVERY_TIME,
        )
        .await;
        let fb = finish_manage(
            &mut outcome,
            0,
            applied,
            "Closed block".to_owned(),
            "Kill failed",
        );
        assert!(!fb.is_error);
        assert_eq!(
            outcome
                .choices
                .iter()
                .filter(|t| t.server_index == 0)
                .count(),
            1
        );
        assert_eq!(outcome.choices[0].window_block_count, 1);

        // 5. Kill window:1 -> session:1 remains with 0 windows.
        let applied = apply_manage(
            &outcome.servers[0],
            ManageOp::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Window("window:1".to_owned()),
                },
            },
            Instant::now() + DISCOVERY_TIME,
            DISCOVERY_TIME,
        )
        .await;
        let fb = finish_manage(
            &mut outcome,
            0,
            applied,
            "Closed window".to_owned(),
            "Kill failed",
        );
        assert!(!fb.is_error);
        assert_eq!(
            outcome
                .choices
                .iter()
                .filter(|t| t.server_index == 0)
                .count(),
            0
        );
        assert_eq!(
            outcome
                .sessions
                .iter()
                .filter(|s| s.server_index == 0)
                .count(),
            1
        );

        // 6. Kill session:1 -> server 0 has 0 sessions, server 1 target's session_index remaps to 0.
        let applied = apply_manage(
            &outcome.servers[0],
            ManageOp::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Session,
                },
            },
            Instant::now() + DISCOVERY_TIME,
            DISCOVERY_TIME,
        )
        .await;
        let fb = finish_manage(
            &mut outcome,
            0,
            applied,
            "Destroyed session".to_owned(),
            "Kill failed",
        );
        assert!(!fb.is_error);
        assert_eq!(outcome.sessions.len(), 1);
        assert_eq!(outcome.sessions[0].server_index, 1);
        assert_eq!(outcome.choices.len(), 1);
        assert_eq!(outcome.choices[0].server_index, 1);
        assert_eq!(outcome.choices[0].session_index, 0);
    }

    #[tokio::test]
    async fn apply_manage_refreshes_on_404_status_and_skips_500() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use futures_util::SinkExt;
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let status_to_return = Arc::new(AtomicUsize::new(404));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status_flag = Arc::clone(&status_to_return);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let status_flag = Arc::clone(&status_flag);
                tokio::spawn(async move {
                    #[allow(
                        clippy::result_large_err,
                        reason = "tungstenite fixes the callback error type"
                    )]
                    let mut ws = accept_hdr_async(stream, |req: &Request, mut res: Response| {
                        if let Some(proto) = req.headers().get("Sec-WebSocket-Protocol") {
                            res.headers_mut()
                                .insert("Sec-WebSocket-Protocol", proto.clone());
                        }
                        Ok(res)
                    })
                    .await
                    .unwrap();

                    let _ = ws.next().await;
                    ws.send(Message::text(
                        json!({"type": "welcome", "api_revision": crate::rex::proto::API_REVISION})
                            .to_string(),
                    ))
                    .await
                    .unwrap();

                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = req["id"].as_str().unwrap();
                        let msg = match req["method"].as_str().unwrap() {
                            "session.attach" => json!({
                                "type": "response",
                                "id": id,
                                "seq": 0,
                                "payload": {"session_id": "session:1"}
                            }),
                            "session.close_window" => {
                                let status = status_flag.load(Ordering::Relaxed);
                                json!({
                                    "type": "response",
                                    "id": id,
                                    "seq": 0,
                                    "error": {
                                        "code": "custom_code",
                                        "message": "gone",
                                        "status": status
                                    }
                                })
                            }
                            "session.attach_all" => json!({
                                "type": "response",
                                "id": id,
                                "seq": 0,
                                "payload": {"sessions": []}
                            }),
                            other => panic!("unexpected method {other}"),
                        };
                        ws.send(Message::text(msg.to_string())).await.unwrap();
                    }
                });
            }
        });

        let server = Server {
            name: "office".to_owned(),
            address: format!("http://{addr}").parse().unwrap(),
        };
        let target = ManageTarget {
            server_index: 0,
            session_id: "session:1".to_owned(),
            scope: ManageScope::Window("window:1".to_owned()),
        };

        let applied_404 = apply_manage(
            &server,
            ManageOp::Kill {
                target: target.clone(),
            },
            Instant::now() + DISCOVERY_TIME,
            DISCOVERY_TIME,
        )
        .await;
        assert!(applied_404.result.is_err());
        assert!(matches!(applied_404.refreshed, Some(Ok(_))));

        status_to_return.store(500, Ordering::Relaxed);
        let applied_500 = apply_manage(
            &server,
            ManageOp::Kill {
                target: target.clone(),
            },
            Instant::now() + DISCOVERY_TIME,
            DISCOVERY_TIME,
        )
        .await;
        assert!(applied_500.result.is_err());
        assert!(applied_500.refreshed.is_none());
    }
}
