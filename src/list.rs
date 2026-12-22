use std::collections::HashMap;

use anyhow::{Context, Result};
use futures_util::future::join_all;
use serde_json::Value;
use tokio::time::{Instant, timeout_at};

use crate::config::{self, DISCOVERY_TIME, Server, ServerConfig};
use crate::discovery::{LocalDiscovery, NO_SERVER_FOUND, fan_out, probe_local};
use crate::rex::control::Control;
use crate::rex::{BlockRef, ServerAddress};
use crate::session;
use crate::text::{clean_one_line, clean_truncated};
use unicode_width::UnicodeWidthStr;

struct MultiListReport {
    groups: Vec<(String, Vec<String>)>,
    errors: Vec<String>,
    reachable: usize,
}

pub(crate) async fn list(server_config: &ServerConfig) -> Result<()> {
    match server_config {
        ServerConfig::Explicit(_) | ServerConfig::Env(_) => {
            let (_addr, ctrl, _events) = server_config.connect().await?;
            list_single_with_control(ctrl).await
        }
        ServerConfig::Default => {
            let saved = config::load_saved_servers("ls")?;
            if saved.configured == 0 {
                let Some((_addr, ctrl, _events)) = Control::connect_local_if_running(&[]).await
                else {
                    anyhow::bail!("{NO_SERVER_FOUND}");
                };
                return list_single_with_control(ctrl).await;
            }
            list_multi(saved.servers).await
        }
    }
}

async fn list_single_with_control(mut ctrl: Control) -> Result<()> {
    let sessions = session::list_all(&mut ctrl).await?;
    if sessions.is_empty() {
        println!("no sessions");
        return Ok(());
    }
    for line in format_sessions(&mut ctrl, sessions, Instant::now() + DISCOVERY_TIME).await {
        println!("{line}");
    }
    Ok(())
}

async fn list_multi(servers: Vec<Server>) -> Result<()> {
    let deadline = Instant::now() + DISCOVERY_TIME;
    let report = collect_multi_list(
        servers,
        async |excluded| probe_local(LocalDiscovery::Optional, excluded).await,
        deadline,
    )
    .await;
    for error in report.errors {
        eprintln!("zrex ls: {error}");
    }
    if report.reachable == 0 {
        anyhow::bail!("no reachable servers");
    }
    if report.groups.is_empty() {
        println!("no sessions");
        return Ok(());
    }
    for (index, (name, lines)) in report.groups.iter().enumerate() {
        if index > 0 {
            println!();
        }
        println!("[{}]", clean_one_line(name));
        for line in lines {
            println!("{line}");
        }
    }
    Ok(())
}

async fn collect_multi_list(
    servers: Vec<Server>,
    local_probe: impl AsyncFnOnce(&[ServerAddress]) -> Result<Option<(ServerAddress, Control)>>,
    deadline: Instant,
) -> MultiListReport {
    let outcome = fan_out(
        servers,
        LocalDiscovery::Optional,
        local_probe,
        deadline,
        "listing timed out",
        |_server, mut ctrl, deadline| async move { list_with_control(&mut ctrl, deadline).await },
    )
    .await;

    let mut errors = Vec::new();
    if let Some(error) = outcome.local_error {
        errors.push(error);
    }
    let mut groups = Vec::new();
    let mut reachable = 0;
    for (server, result) in outcome.entries {
        match result {
            Ok(lines) => {
                reachable += 1;
                if !lines.is_empty() {
                    groups.push((server.name, lines));
                }
            }
            Err(error) => errors.push(format!(
                "{}: {}",
                clean_one_line(&server.name),
                clean_one_line(&format!("{error:#}"))
            )),
        }
    }

    MultiListReport {
        groups,
        errors,
        reachable,
    }
}

async fn list_with_control(ctrl: &mut Control, deadline: Instant) -> Result<Vec<String>> {
    let sessions = timeout_at(deadline, session::list_all(ctrl))
        .await
        .context("listing timed out")??;
    if sessions.is_empty() {
        return Ok(Vec::new());
    }
    Ok(format_sessions(ctrl, sessions, deadline).await)
}

async fn format_sessions(
    ctrl: &mut Control,
    sessions: Vec<Value>,
    deadline: Instant,
) -> Vec<String> {
    let width = sessions
        .iter()
        .map(|session| clean_one_line(session::label_of(session)).width())
        .max()
        .unwrap_or(0);
    let pending_views: Vec<_> = sessions
        .into_iter()
        .map(|entry| {
            let id = session::id_of(&entry);
            let reply = (!id.is_empty()).then(|| session::start_view(ctrl, &id));
            (entry, id, reply)
        })
        .collect();
    let views: Vec<_> = join_all(
        pending_views
            .into_iter()
            .map(|(entry, id, reply)| async move {
                let view = match reply {
                    Some(reply) => session::optional_reply(reply, deadline).await,
                    None => None,
                };
                (entry, id, view)
            }),
    )
    .await;

    let mut pending_titles = Vec::with_capacity(views.len());
    for (entry, id, view) in views {
        let title_calls = match &view {
            Some(view) => start_window_titles(ctrl, &id, view),
            None => Vec::new(),
        };
        pending_titles.push((entry, view, title_calls));
    }

    let resolved: Vec<_> = join_all(pending_titles.into_iter().map(
        |(entry, view, title_calls)| async move {
            let titles = finish_window_titles(title_calls, deadline).await;
            (entry, view, titles)
        },
    ))
    .await;

    let mut lines = Vec::new();
    for (entry, view, titles) in resolved {
        lines.extend(format_session(&entry, view.as_ref(), width, &titles));
    }
    lines
}

type PendingWindowTitle = (String, session::PendingCall, Option<session::PendingCall>);

/// The tab title Rex.app shows comes from the terminal, not the window label.
fn start_window_titles(
    ctrl: &mut Control,
    session_id: &str,
    view: &Value,
) -> Vec<PendingWindowTitle> {
    let mut pending = Vec::new();
    for window in session::windows(view) {
        let Some(block_id) = window.focused_block_id else {
            continue;
        };
        let block = BlockRef::new(session_id, &block_id);
        if let Ok(title_reply) = session::start_terminal_title(ctrl, block) {
            let process_reply = session::start_terminal_process(ctrl, block).ok();
            pending.push((window.id, title_reply, process_reply));
        }
    }
    pending
}

async fn finish_window_titles(
    pending: Vec<PendingWindowTitle>,
    deadline: Instant,
) -> HashMap<String, String> {
    let resolved = join_all(pending.into_iter().map(
        |(window_id, title_reply, process_reply)| async move {
            let (title_reply, process_reply) =
                tokio::join!(session::optional_reply(Ok(title_reply), deadline), async {
                    match process_reply {
                        Some(reply) => session::optional_reply(Ok(reply), deadline).await,
                        None => None,
                    }
                });
            let title = session::resolved_terminal_title(
                title_reply.as_ref(),
                process_reply.as_ref(),
                None,
            );
            (window_id, title)
        },
    ))
    .await;
    resolved
        .into_iter()
        .filter_map(|(window_id, title)| Some((window_id, title?)))
        .collect()
}

fn format_session(
    entry: &Value,
    view: Option<&Value>,
    width: usize,
    titles: &HashMap<String, String>,
) -> Vec<String> {
    let id = clean_one_line(&session::id_of(entry));
    let label = clean_one_line(session::label_of(entry));
    let pad = width.saturating_sub(label.width());
    let mut lines = vec![format!("{label}{}  {id}", " ".repeat(pad))];
    let Some(view) = view else {
        return lines;
    };
    let active = session::active_window_id(view);
    for (number, window) in session::windows(view).iter().enumerate() {
        let win_num = number + 1;
        let mark = if active == Some(window.id.as_str()) {
            "*"
        } else {
            " "
        };
        let window_label = clean_one_line(&window.label);
        let title = titles
            .get(&window.id)
            .map(|title| clean_title(title))
            .unwrap_or_default();
        if title.is_empty() || title == window_label {
            lines.push(format!("  {mark} {win_num}  {window_label}"));
        } else {
            lines.push(format!("  {mark} {win_num}  {window_label} — {title}"));
        }
        if window.blocks.len() > 1 {
            for (b_idx, block) in window.blocks.iter().enumerate() {
                let b_mark = if window.active_block_id.as_deref() == Some(block.id.as_str()) {
                    "*"
                } else {
                    " "
                };
                let block_label = clean_one_line(&block.label);
                lines.push(format!(
                    "    {b_mark} {win_num}.{}  {block_label}",
                    b_idx + 1,
                ));
            }
        }
    }
    lines
}

fn clean_title(title: &str) -> String {
    clean_truncated(title, 80)
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::rex::test_support::{accept_ws, bind_tcp, handshake_control};

    #[test]
    fn formats_sessions_windows_and_splits_for_ls() {
        let entry = json!({"session_id": "session:1", "label": "work"});
        let view = json!({
            "active_window_id": "window:1",
            "windows": [
                {
                    "window_id": "window:1",
                    "label": "Window one",
                    "focused_block_id": "block:2",
                    "zoomed_block_id": "block:1",
                    "layers": [{
                        "layer_id": "layer:1",
                        "blocks": [
                            {"block_id": "block:1", "label": "Block one"},
                            {"block_id": "block:2", "label": "Block two"},
                        ]
                    }]
                },
                {
                    "window_id": "window:2",
                    "label": "Window two",
                    "focused_block_id": "block:3",
                    "layers": [{
                        "layer_id": "layer:2",
                        "blocks": [
                            {"block_id": "block:3", "label": "Block three"},
                        ]
                    }]
                }
            ]
        });
        let windows = session::windows(&view);
        assert_eq!(windows[0].focused_block_id.as_deref(), Some("block:2"));
        let lines = format_session(&entry, Some(&view), 4, &HashMap::new());
        assert_eq!(
            lines,
            vec![
                "work  session:1",
                "  * 1  Window one",
                "    * 1.1  Block one",
                "      1.2  Block two",
                "    2  Window two",
            ]
        );

        let titles = HashMap::from([("window:1".to_owned(), "π - release".to_owned())]);
        let lines = format_session(&entry, Some(&view), 4, &titles);
        assert_eq!(lines[1], "  * 1  Window one — π - release");
        assert_eq!(lines[4], "    2  Window two");
    }

    #[test]
    fn cleans_a_terminal_title_before_printing_it() {
        assert_eq!(clean_title("  π - release  "), "π - release");
        assert_eq!(clean_title("a\x1b[2Jb"), "a [2Jb");
        assert_eq!(clean_title(&"x".repeat(100)).chars().count(), 80);
        assert_eq!(clean_title("\u{7}\u{9}"), "");
    }

    #[test]
    fn clean_truncated_handles_zero_max_chars() {
        assert_eq!(clean_truncated("abc", 0), "");
        assert_eq!(clean_truncated("", 0), "");
        assert_eq!(clean_truncated("abc", 1), "…");
    }

    async fn spawn_mock_ls_server(sessions: Value) -> ServerAddress {
        spawn_ls_server(sessions, true).await
    }

    async fn spawn_ls_server(sessions: Value, answer_views: bool) -> ServerAddress {
        let (listener, server) = bind_tcp().await;
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let sessions = sessions.clone();
                tokio::spawn(async move {
                    let mut ws = accept_ws(stream).await;
                    if handshake_control(&mut ws, None).await.is_none() {
                        return;
                    }

                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = req["id"].as_str().unwrap();
                        let payload = match req["method"].as_str().unwrap() {
                            "session.attach_all" => json!({"sessions": sessions}),
                            "session.view" if !answer_views => continue,
                            "session.view" => json!({
                                "active_window_id": "window:1",
                                "windows": [{
                                    "window_id": "window:1",
                                    "label": "dev",
                                    "focused_block_id": "block:1",
                                    "layers": [{"blocks": [{"block_id": "block:1", "label": "shell"}]}]
                                }]
                            }),
                            "com.superlogical.terminal.title" => json!({"title": "vim"}),
                            "com.superlogical.terminal.process" => {
                                json!({"foreground": null, "child": null})
                            }
                            other => panic!("unexpected method {other}"),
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
        server
    }

    #[tokio::test]
    async fn multi_list_skips_absent_local_lists_saved_servers_and_reports_saved_errors() {
        let office_addr =
            spawn_mock_ls_server(json!([{"session_id": "session:1", "label": "work"}])).await;
        let empty_addr = spawn_mock_ls_server(json!([])).await;

        let (dead_listener, dead_addr) = bind_tcp().await;
        drop(dead_listener);

        let report = collect_multi_list(
            vec![
                Server {
                    name: "dead".to_owned(),
                    address: dead_addr,
                },
                Server {
                    name: "empty".to_owned(),
                    address: empty_addr,
                },
                Server {
                    name: "office".to_owned(),
                    address: office_addr,
                },
            ],
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;

        assert_eq!(report.reachable, 2);
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].starts_with("dead: "));
        assert_eq!(
            report.groups,
            vec![(
                "office".to_owned(),
                vec!["work  session:1".to_owned(), "  * 1  dev — vim".to_owned(),]
            )]
        );
    }

    #[tokio::test]
    async fn multi_list_includes_running_local_and_deduplicates_matching_saved_server() {
        let local_addr =
            spawn_mock_ls_server(json!([{"session_id": "session:0", "label": "home"}])).await;
        let office_addr =
            spawn_mock_ls_server(json!([{"session_id": "session:1", "label": "work"}])).await;

        let report = collect_multi_list(
            vec![Server {
                name: "office".to_owned(),
                address: office_addr,
            }],
            async move |_| {
                let (ctrl, _events) = Control::connect(&local_addr, None).await?;
                Ok(Some((local_addr, ctrl)))
            },
            Instant::now() + DISCOVERY_TIME,
        )
        .await;

        assert_eq!(report.reachable, 2);
        assert!(report.errors.is_empty());
        assert_eq!(report.groups.len(), 2);
        assert_eq!(report.groups[0].0, "local");
        assert_eq!(report.groups[1].0, "office");

        // When local matches a saved server address, it is listed once under the saved name.
        let shared_addr =
            spawn_mock_ls_server(json!([{"session_id": "session:2", "label": "lab"}])).await;
        let shared_copy = shared_addr.clone();
        let deduped = collect_multi_list(
            vec![Server {
                name: "saved-local".to_owned(),
                address: shared_addr,
            }],
            async move |_| {
                let (ctrl, _events) = Control::connect(&shared_copy, None).await?;
                Ok(Some((shared_copy, ctrl)))
            },
            Instant::now() + DISCOVERY_TIME,
        )
        .await;

        assert_eq!(deduped.reachable, 1);
        assert!(deduped.errors.is_empty());
        assert_eq!(deduped.groups.len(), 1);
        assert_eq!(deduped.groups[0].0, "saved-local");
    }

    #[tokio::test]
    async fn ls_window_titles_fall_back_to_foreground_process_when_title_missing_or_stale() {
        let (title_tx, title_rx) = tokio::sync::oneshot::channel();
        let (proc_tx, proc_rx) = tokio::sync::oneshot::channel();
        title_tx
            .send(Ok(json!({
                "title": "old-app",
                "owner": {"pid": 999, "name": "node"}
            })))
            .unwrap();
        proc_tx
            .send(Ok(json!({
                "last_exit": null,
                "foreground": {"pid": 200, "argv0": "-zsh", "name": "zsh"}
            })))
            .unwrap();
        let titles = finish_window_titles(
            vec![(
                "window:1".to_owned(),
                session::PendingCall::from_receiver("com.superlogical.terminal.title", title_rx),
                Some(session::PendingCall::from_receiver(
                    "com.superlogical.terminal.process",
                    proc_rx,
                )),
            )],
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert_eq!(titles.get("window:1").map(String::as_str), Some("zsh"));
    }

    #[test]
    fn format_session_sanitizes_labels_and_compares_cleaned_window_title() {
        let entry = json!({"session_id": "session:1", "label": "work\x1b[31m\n"});
        let view = json!({
            "active_window_id": "window:1",
            "windows": [
                {
                    "window_id": "window:1",
                    "label": "  dev\x1b[2J\n",
                    "focused_block_id": "block:1",
                    "layers": [{
                        "layer_id": "layer:1",
                        "blocks": [
                            {"block_id": "block:1", "label": "shell\x07\n"},
                            {"block_id": "block:2", "label": "logs\x1b]0;pwn\x07"},
                        ]
                    }]
                },
                {
                    "window_id": "window:2",
                    "label": "  editor\n",
                    "focused_block_id": "block:3",
                    "layers": [{
                        "layer_id": "layer:2",
                        "blocks": [
                            {"block_id": "block:3", "label": "vim"},
                        ]
                    }]
                }
            ]
        });
        let titles = HashMap::from([
            ("window:1".to_owned(), "vim".to_owned()),
            ("window:2".to_owned(), "editor".to_owned()),
        ]);

        let lines = format_session(&entry, Some(&view), 9, &titles);
        assert_eq!(
            lines,
            vec![
                "work [31m  session:1",
                "  * 1  dev [2J — vim",
                "    * 1.1  shell",
                "      1.2  logs ]0;pwn",
                "    2  editor",
            ]
        );
    }

    #[tokio::test]
    async fn silent_view_returns_session_summary_by_deadline() {
        let addr =
            spawn_ls_server(json!([{"session_id":"session:1", "label":"work"}]), false).await;
        let (mut ctrl, _events) = Control::connect(&addr, None).await.unwrap();
        let sessions = session::list_all(&mut ctrl).await.unwrap();
        let lines = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            format_sessions(
                &mut ctrl,
                sessions,
                Instant::now() + std::time::Duration::from_millis(30),
            ),
        )
        .await
        .expect("silent view must not stall ls");
        assert_eq!(lines, ["work  session:1"]);
    }

    #[tokio::test]
    async fn format_sessions_computes_width_from_sanitized_labels() {
        let addr = spawn_mock_ls_server(json!([
            {"session_id": "session:1", "label": "work\n\t\x07   "},
            {"session_id": "session:2", "label": "a"},
        ]))
        .await;
        let (mut ctrl, _events) = Control::connect(&addr, None).await.unwrap();
        let sessions = session::list_all(&mut ctrl).await.unwrap();
        let lines = format_sessions(&mut ctrl, sessions, Instant::now() + DISCOVERY_TIME).await;
        assert_eq!(lines[0], "work  session:1");
        assert_eq!(lines[2], "a     session:2");
    }

    #[tokio::test]
    async fn format_sessions_aligns_wide_cjk_labels() {
        let addr = spawn_mock_ls_server(json!([
            {"session_id": "session:1", "label": "開発"},
            {"session_id": "session:2", "label": "ab"},
        ]))
        .await;
        let (mut ctrl, _events) = Control::connect(&addr, None).await.unwrap();
        let sessions = session::list_all(&mut ctrl).await.unwrap();
        let lines = format_sessions(&mut ctrl, sessions, Instant::now() + DISCOVERY_TIME).await;
        // "開発" has display width 4 (2 chars), so "ab" gets 2 spaces of padding.
        assert_eq!(lines[0], "開発  session:1");
        assert_eq!(lines[2], "ab    session:2");
    }
}
