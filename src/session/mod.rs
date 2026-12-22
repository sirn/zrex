use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::rex::BlockRef;
use crate::rex::control::Control;

pub mod terminal;
pub mod tunnel;

pub use crate::rex::control::PendingCall;
pub use terminal::{
    ListeningPort, MAX_BLOB_BYTES, MAX_TOTAL_BLOB_BYTES, active_window_id, block_of, ensure_window,
    fallback_title_for, has_agent_process, has_block, is_default_window_label, is_known_agent_name,
    live_terminal_title, new_window, owner_of, process_name, read_blob, resolve_block,
    resolved_terminal_title, select_window, start_terminal_process, start_terminal_program_status,
    start_terminal_title, terminal_ports, windows,
};
pub use tunnel::{TunnelFlavor, TunnelInfo, parse_tunnel_info, start_tunnel_info, tunnel_info};

pub async fn optional_reply(call: Result<PendingCall>, deadline: Instant) -> Option<Value> {
    call.ok()?.wait_until(deadline).await.ok()
}

/// Attaches the control connection to `session_id`. Mutating session, window,
/// or block RPCs require prior `attach` (or `session.bootstrap`).
pub async fn attach(ctrl: &mut Control, session_id: &str) -> Result<()> {
    ctrl.call("session.attach", json!({"session_id": session_id}))
        .await?;
    Ok(())
}

pub async fn list(ctrl: &mut Control) -> Result<Vec<Value>> {
    let reply = ctrl.call("session.list", Value::Null).await?;
    Ok(sessions_of(&reply))
}

/// `session.attach_all` lets the client read every session's view without
/// joining or mutating any session.
pub async fn list_all(ctrl: &mut Control) -> Result<Vec<Value>> {
    let reply = ctrl
        .call("session.attach_all", json!({"event_scope": "session"}))
        .await?;
    Ok(sessions_of(&reply))
}

fn sessions_of(reply: &Value) -> Vec<Value> {
    reply
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

pub async fn view(ctrl: &mut Control, session_id: &str) -> Result<Value> {
    ctrl.call("session.view", json!({"session_id": session_id}))
        .await
}

pub fn start_view(ctrl: &mut Control, session_id: &str) -> Result<PendingCall> {
    ctrl.start_call_guarded("session.view", json!({"session_id": session_id}))
}

/// Destroys a session. Requires prior `session::attach` (or `session.bootstrap`).
pub async fn destroy(ctrl: &mut Control, session_id: &str) -> Result<()> {
    ctrl.call("session.destroy", json!({"session_id": session_id}))
        .await?;
    Ok(())
}

/// Renames a session. Requires prior `session::attach` (or `session.bootstrap`).
pub async fn set_label(ctrl: &mut Control, session_id: &str, label: &str) -> Result<()> {
    ctrl.call(
        "session.set_label",
        json!({"session_id": session_id, "label": label}),
    )
    .await?;
    Ok(())
}

/// Renames a window. Requires prior `session::attach` (or `session.bootstrap`).
pub async fn set_window_label(
    ctrl: &mut Control,
    session_id: &str,
    window_id: &str,
    label: &str,
) -> Result<()> {
    ctrl.call(
        "session.set_window_label",
        json!({"session_id": session_id, "window_id": window_id, "label": label}),
    )
    .await?;
    Ok(())
}

/// Renames a block. Requires prior `session::attach` (or `session.bootstrap`).
pub async fn set_block_label(ctrl: &mut Control, block: BlockRef<'_>, label: &str) -> Result<()> {
    ctrl.call(
        "session.set_block_label",
        json!({"session_id": block.session_id, "block_id": block.block_id, "label": label}),
    )
    .await?;
    Ok(())
}

/// Closes a window. Requires prior `session::attach` (or `session.bootstrap`).
pub async fn close_window(ctrl: &mut Control, session_id: &str, window_id: &str) -> Result<()> {
    ctrl.call(
        "session.close_window",
        json!({"session_id": session_id, "window_id": window_id}),
    )
    .await?;
    Ok(())
}

/// Closes a block. Requires prior `session::attach` (or `session.bootstrap`).
pub async fn close_block(ctrl: &mut Control, block: BlockRef<'_>) -> Result<()> {
    ctrl.call(
        "block.close",
        json!({"session_id": block.session_id, "block_id": block.block_id}),
    )
    .await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockRecord {
    pub block_id: String,
    pub label: String,
    pub creator_name: Option<String>,
    pub flavor: Option<String>,
    pub placement: String,
    pub window_id: Option<String>,
    pub owner: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientRecord {
    pub client_id: String,
    pub label: Option<String>,
    pub connection_state: String,
}

pub fn start_list_blocks(ctrl: &mut Control, session_id: &str) -> Result<PendingCall> {
    ctrl.start_call_guarded("session.list_blocks", json!({"session_id": session_id}))
}

pub async fn list_blocks(ctrl: &mut Control, session_id: &str) -> Result<Vec<BlockRecord>> {
    let reply = start_list_blocks(ctrl, session_id)?.finish().await?;
    Ok(parse_block_records(&reply))
}

pub fn start_list_clients(ctrl: &mut Control, session_id: &str) -> Result<PendingCall> {
    ctrl.start_call_guarded("session.list_clients", json!({"session_id": session_id}))
}

pub async fn list_clients(ctrl: &mut Control, session_id: &str) -> Result<Vec<ClientRecord>> {
    let reply = start_list_clients(ctrl, session_id)?.finish().await?;
    Ok(parse_client_records(&reply))
}

/// Creates a detached block. Requires prior `session::attach` (or `session.bootstrap`).
pub async fn new_block(
    ctrl: &mut Control,
    session_id: &str,
    flavor: &str,
    options: Value,
    label: Option<&str>,
) -> Result<String> {
    let mut payload = json!({
        "session_id": session_id,
        "flavor": flavor,
        "options": options,
    });
    if let Some(label) = label {
        payload["label"] = json!(label);
    }
    let reply = ctrl.call("session.new_block", payload).await?;
    reply
        .get("block_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("session.new_block returned no block_id"))
}

/// Claims or updates ownership of a block. Requires prior `session::attach` (or `session.bootstrap`).
pub async fn own_block(
    ctrl: &mut Control,
    block: BlockRef<'_>,
    mode: &str,
) -> Result<Option<String>> {
    let reply = ctrl
        .call(
            "session.own_block",
            json!({
                "session_id": block.session_id,
                "block_ids": [block.block_id],
                "mode": mode,
            }),
        )
        .await?;
    Ok(parse_own_block_owner(&reply, block.block_id))
}

pub async fn resolve_session(
    ctrl: &mut Control,
    explicit: Option<&str>,
    env_session: Option<&str>,
) -> Result<(String, String)> {
    let sessions = list(ctrl).await?;
    resolve_session_from(&sessions, explicit, env_session)
}

pub(crate) fn opt_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

pub fn parse_block_records(reply: &Value) -> Vec<BlockRecord> {
    let Some(blocks) = reply.get("blocks").and_then(Value::as_array) else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|block| {
            let block_id = block.get("block_id").and_then(Value::as_str)?.to_owned();
            Some(BlockRecord {
                block_id,
                label: block
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                creator_name: opt_str(block, "creator_name"),
                flavor: opt_str(block, "flavor"),
                placement: block
                    .get("placement")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                window_id: opt_str(block, "window_id"),
                owner: opt_str(block, "owner"),
            })
        })
        .collect()
}

pub fn parse_client_records(reply: &Value) -> Vec<ClientRecord> {
    let Some(clients) = reply.get("clients").and_then(Value::as_array) else {
        return Vec::new();
    };
    clients
        .iter()
        .filter_map(|client| {
            let client_id = client.get("client_id").and_then(Value::as_str)?.to_owned();
            let label = client.get("info").and_then(|info| opt_str(info, "label"));
            let connection_state = client
                .get("connection_state")
                .and_then(Value::as_str)
                .filter(|state| !state.is_empty())
                .unwrap_or("connected")
                .to_owned();
            Some(ClientRecord {
                client_id,
                label,
                connection_state,
            })
        })
        .collect()
}

fn parse_own_block_owner(reply: &Value, block_id: &str) -> Option<String> {
    if let Some(owner) = opt_str(reply, "owner") {
        return Some(owner);
    }
    if let Some(owner) = reply
        .get("owners")
        .and_then(|owners| owners.get(block_id))
        .and_then(Value::as_str)
        .filter(|owner| !owner.is_empty())
    {
        return Some(owner.to_owned());
    }
    reply
        .get("blocks")
        .and_then(Value::as_array)
        .and_then(|blocks| {
            blocks
                .iter()
                .find(|entry| entry.get("block_id").and_then(Value::as_str) == Some(block_id))
        })
        .and_then(|entry| opt_str(entry, "owner"))
}

fn resolve_session_from(
    sessions: &[Value],
    explicit: Option<&str>,
    env_session: Option<&str>,
) -> Result<(String, String)> {
    if sessions.is_empty() {
        bail!("no sessions on server");
    }
    let selector = explicit
        .filter(|value| !value.is_empty())
        .or_else(|| env_session.filter(|value| !value.is_empty()));
    if let Some(target) = selector {
        if let Some(session) = select_session(sessions, Some(target)) {
            return Ok((id_of(session), label_of(session).to_owned()));
        }
        let known = format_session_candidates(sessions);
        bail!("no session matches {target}. The server has:\n{known}");
    }
    if sessions.len() == 1 {
        let session = &sessions[0];
        return Ok((id_of(session), label_of(session).to_owned()));
    }
    let known = format_session_candidates(sessions);
    bail!("multiple sessions exist; select one with -s/--session or REX_SESSION:\n{known}")
}

fn format_session_candidates(sessions: &[Value]) -> String {
    sessions
        .iter()
        .map(|session| format!("  {} ({})", label_of(session), id_of(session)))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn matches(session: &Value, target: &str) -> bool {
    let id = id_of(session);
    id == target
        || label_of(session).eq_ignore_ascii_case(target)
        || (target.len() >= 4 && id.ends_with(target))
}

pub fn select_session<'a>(sessions: &'a [Value], target: Option<&str>) -> Option<&'a Value> {
    match target {
        Some(target) => sessions.iter().find(|session| matches(session, target)),
        None => sessions.first(),
    }
}

pub async fn find_or_create(ctrl: &mut Control, target: &str) -> Result<String> {
    let sessions = list(ctrl).await?;
    match select_session(&sessions, Some(target)) {
        Some(session) => Ok(id_of(session)),
        None => create(ctrl, Some(target)).await,
    }
}

pub async fn pick(ctrl: &mut Control, target: Option<&str>) -> Result<String> {
    let sessions = list(ctrl).await?;
    if sessions.is_empty() {
        bail!("the server has no sessions");
    }
    if let Some(session) = select_session(&sessions, target) {
        return Ok(id_of(session));
    }
    let target = target.expect("a nonempty session list has a default");
    let known = sessions
        .iter()
        .map(|session| format!("  {} ({})", label_of(session), id_of(session)))
        .collect::<Vec<_>>()
        .join("\n");
    bail!("no session matches {target}. The server has:\n{known}")
}

pub async fn create(ctrl: &mut Control, label: Option<&str>) -> Result<String> {
    let mut payload = json!({
        "initial_windows": [{
            "layout": {"block": {"flavor": "com.superlogical.terminal.shell"}},
        }],
    });
    if let Some(label) = label {
        payload["label"] = json!(label);
    }
    let reply = ctrl.call("session.create", payload).await?;
    reply
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("session.create returned no session"))
}

pub fn id_of(session: &Value) -> String {
    session
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

pub fn label_of(session: &Value) -> &str {
    session.get("label").and_then(Value::as_str).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::terminal::{PortsStatus, TerminalPorts};
    use super::*;
    use crate::rex::test_support::{accept_ws, bind_tcp, handshake_control};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    fn session(id: &str, label: &str) -> Value {
        json!({"session_id": id, "label": label})
    }

    #[test]
    fn names_match_a_label_an_id_or_the_tail_of_an_id() {
        let work = session("session:01a1a9ff-0560", "work");
        assert!(matches(&work, "work"));
        assert!(matches(&work, "WORK"));
        assert!(matches(&work, "session:01a1a9ff-0560"));
        assert!(matches(&work, "0560"));
        assert!(!matches(&work, "056"));
        assert!(!matches(&work, "rest"));
    }

    #[test]
    fn parses_block_records_client_records_and_own_block_owner() {
        let blocks = parse_block_records(&json!({
            "blocks": [
                {
                    "block_id": "block:tun1",
                    "label": "fwd -L 8080:localhost:3000",
                    "creator_name": "com.superlogical.tunnel",
                    "flavor": "com.superlogical.tunnel.dial",
                    "placement": "detached",
                    "owner": "client:1"
                },
                {
                    "block_id": "block:term1",
                    "label": "shell",
                    "placement": "window",
                    "window_id": "window:1"
                }
            ]
        }));
        assert_eq!(
            blocks,
            vec![
                BlockRecord {
                    block_id: "block:tun1".to_owned(),
                    label: "fwd -L 8080:localhost:3000".to_owned(),
                    creator_name: Some("com.superlogical.tunnel".to_owned()),
                    flavor: Some("com.superlogical.tunnel.dial".to_owned()),
                    placement: "detached".to_owned(),
                    window_id: None,
                    owner: Some("client:1".to_owned()),
                },
                BlockRecord {
                    block_id: "block:term1".to_owned(),
                    label: "shell".to_owned(),
                    creator_name: None,
                    flavor: None,
                    placement: "window".to_owned(),
                    window_id: Some("window:1".to_owned()),
                    owner: None,
                },
            ]
        );

        let clients = parse_client_records(&json!({
            "clients": [
                {
                    "client_id": "client:1",
                    "info": {"kind": "cli", "label": "workstation"}
                },
                {
                    "client_id": "client:2",
                    "info": {"kind": "cli", "label": "laptop"},
                    "connection_state": "lost"
                }
            ]
        }));
        assert_eq!(
            clients,
            vec![
                ClientRecord {
                    client_id: "client:1".to_owned(),
                    label: Some("workstation".to_owned()),
                    connection_state: "connected".to_owned(),
                },
                ClientRecord {
                    client_id: "client:2".to_owned(),
                    label: Some("laptop".to_owned()),
                    connection_state: "lost".to_owned(),
                },
            ]
        );

        assert_eq!(
            parse_own_block_owner(&json!({"owner": "client:9"}), "block:1").as_deref(),
            Some("client:9")
        );
        assert_eq!(
            parse_own_block_owner(&json!({"owners": {"block:1": "client:8"}}), "block:1")
                .as_deref(),
            Some("client:8")
        );
        assert_eq!(
            parse_own_block_owner(
                &json!({"blocks": [{"block_id": "block:1", "owner": "client:7"}]}),
                "block:1"
            )
            .as_deref(),
            Some("client:7")
        );
        assert_eq!(
            parse_own_block_owner(&json!({"revision": 4}), "block:1"),
            None
        );
    }

    #[test]
    fn resolve_session_handles_single_multiple_and_explicit() {
        let empty: Vec<Value> = Vec::new();
        assert!(
            resolve_session_from(&empty, None, None)
                .unwrap_err()
                .to_string()
                .contains("no sessions on server")
        );

        let single = vec![session("session:1111", "work")];
        assert_eq!(
            resolve_session_from(&single, None, None).unwrap(),
            ("session:1111".to_owned(), "work".to_owned())
        );

        let multiple = vec![
            session("session:1111", "work"),
            session("session:2222", "staging"),
        ];
        let ambiguous = resolve_session_from(&multiple, None, None)
            .unwrap_err()
            .to_string();
        assert!(ambiguous.contains("work"));
        assert!(ambiguous.contains("staging"));

        assert_eq!(
            resolve_session_from(&multiple, Some("staging"), Some("work")).unwrap(),
            ("session:2222".to_owned(), "staging".to_owned())
        );
        assert_eq!(
            resolve_session_from(&multiple, None, Some("work")).unwrap(),
            ("session:1111".to_owned(), "work".to_owned())
        );
        assert!(resolve_session_from(&multiple, Some("missing"), None).is_err());
    }

    #[tokio::test]
    async fn picks_creates_and_ensures_windows() {
        let (listener, server) = bind_tcp().await;

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            handshake_control(&mut ws, None).await.unwrap();

            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap();
                let method = req["method"].as_str().unwrap();
                let payload = match method {
                    "session.list" => json!({
                        "sessions": [{"session_id": "session:1111-aaaa", "label": "work"}]
                    }),
                    "session.create" => {
                        if let Some(label) = req["payload"].get("label").and_then(Value::as_str) {
                            json!({"session_id": format!("session:2222-{label}")})
                        } else {
                            json!({"session_id": "session:2222-default"})
                        }
                    }
                    "session.view" => json!({
                        "active_window_id": "window:1",
                        "windows": [{"window_id": "window:1", "label": "editor", "focused_block_id": "block:1"}]
                    }),
                    "session.new_window" => {
                        assert_eq!(req["payload"]["focus"], json!(false));
                        if let Some(label) =
                            req["payload"].get("window_label").and_then(Value::as_str)
                        {
                            json!({"window_id": format!("window:{label}")})
                        } else {
                            json!({"window_id": "window:default"})
                        }
                    }
                    "session.set_label" => {
                        assert_eq!(req["payload"]["session_id"], "session:1111-aaaa");
                        assert_eq!(req["payload"]["label"], "renamed-session");
                        json!({"revision": 2})
                    }
                    "session.set_window_label" => {
                        assert_eq!(req["payload"]["session_id"], "session:1111-aaaa");
                        assert_eq!(req["payload"]["window_id"], "window:1");
                        assert_eq!(req["payload"]["label"], "renamed-window");
                        json!({"revision": 3})
                    }
                    "session.set_block_label" => {
                        assert_eq!(req["payload"]["session_id"], "session:1111-aaaa");
                        assert_eq!(req["payload"]["block_id"], "block:1");
                        assert_eq!(req["payload"]["label"], "");
                        json!({"revision": 4})
                    }
                    "session.close_window" => {
                        assert_eq!(req["payload"]["session_id"], "session:1111-aaaa");
                        assert_eq!(req["payload"]["window_id"], "window:1");
                        json!({"revision": 5})
                    }
                    "block.close" => {
                        assert_eq!(req["payload"]["session_id"], "session:1111-aaaa");
                        assert_eq!(req["payload"]["block_id"], "block:1");
                        json!({"block_id": "block:1", "revision": 6})
                    }
                    "com.superlogical.terminal.program_status" => {
                        assert_eq!(req["payload"]["session_id"], "session:1111-aaaa");
                        assert_eq!(req["payload"]["block_id"], "block:1");
                        json!({"status": "running"})
                    }
                    other => panic!("unexpected method {other}"),
                };
                ws.send(Message::text(
                    json!({"type": "response", "id": id, "seq": 0, "payload": payload}).to_string(),
                ))
                .await
                .unwrap();
            }
        });

        let (mut ctrl, _events) = Control::connect(&server, None).await.unwrap();

        assert_eq!(pick(&mut ctrl, None).await.unwrap(), "session:1111-aaaa");
        assert_eq!(
            pick(&mut ctrl, Some("aaaa")).await.unwrap(),
            "session:1111-aaaa"
        );
        assert!(pick(&mut ctrl, Some("missing")).await.is_err());

        assert_eq!(
            find_or_create(&mut ctrl, "work").await.unwrap(),
            "session:1111-aaaa"
        );
        assert_eq!(
            find_or_create(&mut ctrl, "fresh").await.unwrap(),
            "session:2222-fresh"
        );
        assert_eq!(
            create(&mut ctrl, None).await.unwrap(),
            "session:2222-default"
        );
        assert_eq!(
            create(&mut ctrl, Some("named")).await.unwrap(),
            "session:2222-named"
        );

        assert_eq!(
            ensure_window(&mut ctrl, "session:1111-aaaa", "1", None)
                .await
                .unwrap(),
            ("window:1".to_owned(), None)
        );
        assert_eq!(
            ensure_window(&mut ctrl, "session:1111-aaaa", "1.2", None)
                .await
                .unwrap(),
            ("window:1".to_owned(), Some("2".to_owned()))
        );
        assert_eq!(
            ensure_window(&mut ctrl, "session:1111-aaaa", "1", Some("2"))
                .await
                .unwrap(),
            ("window:1".to_owned(), Some("2".to_owned()))
        );
        assert!(
            ensure_window(&mut ctrl, "session:1111-aaaa", "2", None)
                .await
                .is_err()
        );
        assert!(
            ensure_window(&mut ctrl, "session:1111-aaaa", "2.1", None)
                .await
                .is_err()
        );
        assert_eq!(
            ensure_window(&mut ctrl, "session:1111-aaaa", "logs", None)
                .await
                .unwrap(),
            ("window:logs".to_owned(), None)
        );
        assert_eq!(
            ensure_window(&mut ctrl, "session:1111-aaaa", "-", None)
                .await
                .unwrap(),
            ("window:default".to_owned(), None)
        );

        set_label(&mut ctrl, "session:1111-aaaa", "renamed-session")
            .await
            .unwrap();
        set_window_label(&mut ctrl, "session:1111-aaaa", "window:1", "renamed-window")
            .await
            .unwrap();
        set_block_label(&mut ctrl, BlockRef::new("session:1111-aaaa", "block:1"), "")
            .await
            .unwrap();
        close_window(&mut ctrl, "session:1111-aaaa", "window:1")
            .await
            .unwrap();
        close_block(&mut ctrl, BlockRef::new("session:1111-aaaa", "block:1"))
            .await
            .unwrap();
        let status =
            start_terminal_program_status(&mut ctrl, BlockRef::new("session:1111-aaaa", "block:1"))
                .unwrap()
                .finish()
                .await
                .unwrap();
        assert_eq!(status["status"], "running");
    }

    #[tokio::test]
    async fn tunnel_and_terminal_port_rpcs_handle_blob_read_and_method_not_found() {
        let (listener, server) = bind_tcp().await;

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            handshake_control(&mut ws, None).await.unwrap();

            let full_ports_json = json!({
                "status": "ok",
                "ports": [
                    {"port": 4000, "address": "127.0.0.1", "protocol": "tcp", "pid": 42},
                    {"port": 53, "address": "127.0.0.1", "protocol": "udp", "pid": 42}
                ],
                "processes": [
                    {"pid": 42, "script": "/srv/api.py", "name": "python3"}
                ]
            })
            .to_string();
            let split = full_ports_json.len() / 2;

            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap();
                let method = req["method"].as_str().unwrap();

                let response = match method {
                    "session.list_blocks" => json!({
                        "type": "response",
                        "id": id,
                        "seq": 0,
                        "payload": {
                            "blocks": [{
                                "block_id": "block:tun1",
                                "label": "fwd -L 8080:localhost:3000",
                                "creator_name": "com.superlogical.tunnel",
                                "flavor": "com.superlogical.tunnel.dial",
                                "placement": "detached",
                                "owner": "client:test"
                            }]
                        }
                    }),
                    "session.list_clients" => json!({
                        "type": "response",
                        "id": id,
                        "seq": 0,
                        "payload": {
                            "clients": [{
                                "client_id": "client:test",
                                "info": {"label": "devbox"}
                            }]
                        }
                    }),
                    "session.new_block" => {
                        assert_eq!(req["payload"]["session_id"], "session:1");
                        assert_eq!(req["payload"]["flavor"], "com.superlogical.tunnel.dial");
                        assert_eq!(req["payload"]["label"], "fwd -L 8080:localhost:3000");
                        json!({
                            "type": "response",
                            "id": id,
                            "seq": 0,
                            "payload": {"block_id": "block:new1", "revision": 2}
                        })
                    }
                    "session.own_block" => {
                        assert_eq!(req["payload"]["session_id"], "session:1");
                        assert_eq!(req["payload"]["block_ids"], json!(["block:tun1"]));
                        assert_eq!(req["payload"]["mode"], "take");
                        json!({
                            "type": "response",
                            "id": id,
                            "seq": 0,
                            "payload": {"owner": "client:test"}
                        })
                    }
                    "com.superlogical.tunnel.info" => {
                        assert_eq!(req["payload"]["args"], json!({}));
                        json!({
                            "type": "response",
                            "id": id,
                            "seq": 0,
                            "payload": {
                                "flavor": "dial",
                                "target": "localhost:3000",
                                "connections": 2
                            }
                        })
                    }
                    "com.superlogical.terminal.ports" => {
                        let block_id = req["payload"]["block_id"].as_str().unwrap();
                        if block_id == "block:unsupported" {
                            json!({
                                "type": "response",
                                "id": id,
                                "seq": 0,
                                "error": {
                                    "code": "method_not_found",
                                    "message": "unknown method",
                                    "status": 404
                                }
                            })
                        } else {
                            json!({
                                "type": "response",
                                "id": id,
                                "seq": 0,
                                "payload": {
                                    "status": "ok",
                                    "truncated": true,
                                    "id": "blob:ports1"
                                }
                            })
                        }
                    }
                    "com.superlogical.terminal.blob_read" => {
                        assert_eq!(req["payload"]["args"]["id"], "blob:ports1");
                        let offset = req["payload"]["args"]["offset"].as_u64().unwrap() as usize;
                        if offset == 0 {
                            json!({
                                "type": "response",
                                "id": id,
                                "seq": 0,
                                "payload": {
                                    "data": &full_ports_json[..split],
                                    "eof": false
                                }
                            })
                        } else {
                            json!({
                                "type": "response",
                                "id": id,
                                "seq": 0,
                                "payload": {
                                    "data": &full_ports_json[offset..],
                                    "eof": true
                                }
                            })
                        }
                    }
                    other => panic!("unexpected method {other}"),
                };

                ws.send(Message::text(response.to_string())).await.unwrap();
            }
        });

        let (mut ctrl, _events) = Control::connect(&server, None).await.unwrap();

        let blocks = list_blocks(&mut ctrl, "session:1").await.unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].block_id, "block:tun1");

        let clients = list_clients(&mut ctrl, "session:1").await.unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].connection_state, "connected");
        assert_eq!(clients[0].label.as_deref(), Some("devbox"));

        let created = new_block(
            &mut ctrl,
            "session:1",
            "com.superlogical.tunnel.dial",
            json!({"host": "localhost", "port": 3000}),
            Some("fwd -L 8080:localhost:3000"),
        )
        .await
        .unwrap();
        assert_eq!(created, "block:new1");

        let owner = own_block(&mut ctrl, BlockRef::new("session:1", "block:tun1"), "take")
            .await
            .unwrap();
        assert_eq!(owner.as_deref(), Some("client:test"));

        let info = tunnel_info(&mut ctrl, BlockRef::new("session:1", "block:tun1"))
            .await
            .unwrap();
        assert_eq!(info.flavor, TunnelFlavor::Dial);
        assert_eq!(info.target.as_deref(), Some("localhost:3000"));
        assert_eq!(info.connections, 2);

        let unsupported =
            terminal_ports(&mut ctrl, BlockRef::new("session:1", "block:unsupported"))
                .await
                .unwrap();
        assert_eq!(
            unsupported,
            TerminalPorts {
                status: PortsStatus::Unsupported,
                ports: Vec::new(),
            }
        );

        let truncated = terminal_ports(&mut ctrl, BlockRef::new("session:1", "block:term1"))
            .await
            .unwrap();
        assert_eq!(
            truncated,
            TerminalPorts {
                status: PortsStatus::Ok,
                ports: vec![ListeningPort {
                    port: 4000,
                    address: "127.0.0.1".to_owned(),
                    protocol: "tcp".to_owned(),
                    pid: Some(42),
                    process_label: Some("api.py".to_owned()),
                }],
            }
        );
    }
}
