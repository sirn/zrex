use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::time::{Instant, timeout_at};

use crate::config::Server;
use crate::rex::{ServerAddress, control::Control};
use crate::text::clean_one_line;

pub const NO_SERVER_FOUND: &str = "no Rex server found; start a local Rex server, pass --server / set REX_SERVER, or configure ~/.config/zrex/config.toml";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalDiscovery {
    None,
    Optional,
    Required,
}

pub struct FanOutOutcome<T> {
    pub entries: Vec<(Server, Result<T>)>,
    pub local_error: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DiscoveryEvent<T> {
    pub slot: usize,
    pub outcome: ProbeOutcome<T>,
}

#[derive(Debug)]
pub enum ProbeOutcome<T> {
    Connected {
        server: Server,
        value: T,
    },
    Skipped,
    /// `server` is `None` when local server detection itself failed before a
    /// server address was resolved.
    Failed {
        server: Option<Server>,
        error: anyhow::Error,
    },
}

/// `anyhow::Error` has no equality of its own, so two failures are equal when
/// they read the same.
impl<T: PartialEq> PartialEq for ProbeOutcome<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Connected { server, value },
                Self::Connected {
                    server: other_server,
                    value: other_value,
                },
            ) => server == other_server && value == other_value,
            (Self::Skipped, Self::Skipped) => true,
            (
                Self::Failed { server, error },
                Self::Failed {
                    server: other_server,
                    error: other_error,
                },
            ) => server == other_server && format!("{error:#}") == format!("{other_error:#}"),
            _ => false,
        }
    }
}

impl<T: Eq> Eq for ProbeOutcome<T> {}

impl<T> ProbeOutcome<T> {
    pub fn warning_message(&self) -> Option<String> {
        let Self::Failed { server, error } = self else {
            return None;
        };
        let detail = clean_one_line(&format!("{error:#}"));
        Some(match server {
            Some(server) => format!("{}: {detail}", clean_one_line(&server.name)),
            None => detail,
        })
    }
}

/// Streams per-server discovery outcomes as each local probe or saved-server
/// connection finishes, deduplicating the local server against `servers` by
/// normalized address.
pub struct DiscoveryStream<'a, T> {
    pending: Vec<(usize, String)>,
    futures: FuturesUnordered<Pin<Box<dyn Future<Output = DiscoveryEvent<T>> + 'a>>>,
}

impl<'a, T: 'a> DiscoveryStream<'a, T> {
    pub fn new<P, F, Fut>(
        servers: Vec<Server>,
        local_mode: LocalDiscovery,
        local_probe: P,
        deadline: Instant,
        timeout_context: &'static str,
        query: F,
    ) -> Self
    where
        P: AsyncFnOnce(&[ServerAddress]) -> Result<Option<(ServerAddress, Control)>> + 'a,
        F: Fn(Server, Control, Instant) -> Fut + 'a,
        Fut: Future<Output = Result<T>> + 'a,
    {
        let query = Arc::new(query);
        let local_query = Arc::clone(&query);
        Self::new_with_runner(
            servers,
            local_mode,
            local_probe,
            deadline,
            move |server, ctrl, deadline| local_query(server, ctrl, deadline),
            move |server, deadline| {
                let query = Arc::clone(&query);
                async move {
                    match timeout_at(
                        deadline,
                        Control::connect_once(&server.address, None, crate::rex::CONNECT_TIME),
                    )
                    .await
                    .context(timeout_context)
                    {
                        Ok(Ok((ctrl, _events))) => {
                            match query(server.clone(), ctrl, deadline).await {
                                Ok(value) => ProbeOutcome::Connected { server, value },
                                Err(error) => ProbeOutcome::Failed {
                                    server: Some(server),
                                    error,
                                },
                            }
                        }
                        Ok(Err(error)) | Err(error) => ProbeOutcome::Failed {
                            server: Some(server),
                            error,
                        },
                    }
                }
            },
        )
    }

    pub fn new_with_runner<P, F, Fut, R, RFut>(
        servers: Vec<Server>,
        local_mode: LocalDiscovery,
        local_probe: P,
        deadline: Instant,
        local_query: F,
        server_runner: R,
    ) -> Self
    where
        P: AsyncFnOnce(&[ServerAddress]) -> Result<Option<(ServerAddress, Control)>> + 'a,
        F: Fn(Server, Control, Instant) -> Fut + 'a,
        Fut: Future<Output = Result<T>> + 'a,
        R: Fn(Server, Instant) -> RFut + 'a,
        RFut: Future<Output = ProbeOutcome<T>> + 'a,
    {
        let saved_addresses: Vec<ServerAddress> = servers
            .iter()
            .map(|server| server.address.clone())
            .collect();
        let mut pending = Vec::with_capacity(servers.len() + 1);
        let futures: FuturesUnordered<Pin<Box<dyn Future<Output = DiscoveryEvent<T>> + 'a>>> =
            FuturesUnordered::new();

        if local_mode != LocalDiscovery::None {
            pending.push((0, "local".to_owned()));
            futures.push(Box::pin(async move {
                let outcome = match timeout_at(deadline, local_probe(&saved_addresses)).await {
                    Err(_) => ProbeOutcome::Failed {
                        server: None,
                        error: anyhow!("local server detection timed out"),
                    },
                    Ok(Err(error)) => ProbeOutcome::Failed {
                        server: None,
                        error,
                    },
                    Ok(Ok(None)) => match local_mode {
                        LocalDiscovery::Optional => ProbeOutcome::Skipped,
                        LocalDiscovery::Required => ProbeOutcome::Failed {
                            server: None,
                            error: anyhow!("local: server is not running"),
                        },
                        LocalDiscovery::None => unreachable!(),
                    },
                    Ok(Ok(Some((address, ctrl)))) => {
                        if saved_addresses.contains(&address) {
                            ProbeOutcome::Skipped
                        } else {
                            let server = Server {
                                name: "local".to_owned(),
                                address,
                            };
                            match local_query(server.clone(), ctrl, deadline).await {
                                Ok(value) => ProbeOutcome::Connected { server, value },
                                Err(error) => ProbeOutcome::Failed {
                                    server: Some(server),
                                    error,
                                },
                            }
                        }
                    }
                };
                DiscoveryEvent { slot: 0, outcome }
            }));
        }

        for (idx, server) in servers.into_iter().enumerate() {
            let slot = idx + 1;
            let name = clean_one_line(&server.name);
            pending.push((slot, name));
            let fut = server_runner(server, deadline);
            futures.push(Box::pin(async move {
                let outcome = fut.await;
                DiscoveryEvent { slot, outcome }
            }));
        }

        Self { pending, futures }
    }

    pub fn pending_names(&self) -> Vec<String> {
        self.pending.iter().map(|(_, name)| name.clone()).collect()
    }

    pub async fn next(&mut self) -> Option<DiscoveryEvent<T>> {
        let event = self.futures.next().await?;
        self.pending.retain(|&(slot, _)| slot != event.slot);
        Some(event)
    }
}

pub async fn probe_local(
    mode: LocalDiscovery,
    excluded: &[ServerAddress],
) -> Result<Option<(ServerAddress, Control)>> {
    match mode {
        LocalDiscovery::None => Ok(None),
        LocalDiscovery::Optional => Ok(Control::connect_local_if_running(excluded)
            .await
            .map(|(address, ctrl, _events)| (address, ctrl))),
        LocalDiscovery::Required => match Control::connect_local_if_running(&[]).await {
            Some((address, ctrl, _events)) => Ok(Some((address, ctrl))),
            None => bail!("local: server is not running"),
        },
    }
}

/// Probes the local server in parallel with saved servers, deduplicating by
/// normalized server address so a local server already listed in `servers` is
/// queried only once under its saved name.
pub async fn fan_out<T, P, F, Fut>(
    servers: Vec<Server>,
    local_mode: LocalDiscovery,
    local_probe: P,
    deadline: Instant,
    timeout_context: &'static str,
    query: F,
) -> FanOutOutcome<T>
where
    P: AsyncFnOnce(&[ServerAddress]) -> Result<Option<(ServerAddress, Control)>>,
    F: Fn(Server, Control, Instant) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let expected_len = servers.len() + 1;
    let mut stream = DiscoveryStream::new(
        servers,
        local_mode,
        local_probe,
        deadline,
        timeout_context,
        query,
    );
    let mut slotted: Vec<(usize, Server, Result<T>)> = Vec::with_capacity(expected_len);
    let mut local_error = None;

    while let Some(event) = stream.next().await {
        match event.outcome {
            ProbeOutcome::Connected { server, value } => {
                slotted.push((event.slot, server, Ok(value)));
            }
            ProbeOutcome::Skipped => {}
            ProbeOutcome::Failed {
                server: Some(server),
                error,
            } => {
                slotted.push((event.slot, server, Err(error)));
            }
            ProbeOutcome::Failed {
                server: None,
                error,
            } => {
                local_error = Some(clean_one_line(&format!("{error:#}")));
            }
        }
    }

    slotted.sort_by_key(|(slot, _, _)| *slot);
    let entries = slotted
        .into_iter()
        .map(|(_, server, result)| (server, result))
        .collect();

    FanOutOutcome {
        entries,
        local_error,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::SinkExt;
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::rex::test_support::{accept_ws, bind_tcp, handshake_control};

    async fn spawn_echo_server(tag: &'static str) -> ServerAddress {
        let (listener, addr) = bind_tcp().await;
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = accept_ws(stream).await;
                    if handshake_control(&mut ws, None).await.is_none() {
                        return;
                    }
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: Value = serde_json::from_str(&text).unwrap();
                        ws.send(Message::text(
                            json!({
                                "type": "response",
                                "id": req["id"],
                                "seq": 1,
                                "payload": {"tag": tag}
                            })
                            .to_string(),
                        ))
                        .await
                        .unwrap();
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn fan_out_orders_local_first_then_saved_and_deduplicates() {
        let local_addr = spawn_echo_server("local-srv").await;
        let saved_a = spawn_echo_server("alpha").await;
        let saved_b = spawn_echo_server("beta").await;

        let servers = vec![
            Server {
                name: "a".to_owned(),
                address: saved_a.clone(),
            },
            Server {
                name: "b".to_owned(),
                address: saved_b.clone(),
            },
        ];

        let probe_addr = local_addr.clone();
        let outcome = fan_out(
            servers.clone(),
            LocalDiscovery::Optional,
            async move |_excluded| {
                let (ctrl, _events) = Control::connect(&probe_addr, None).await?;
                Ok(Some((probe_addr, ctrl)))
            },
            Instant::now() + Duration::from_secs(5),
            "discovery timed out",
            |_server, mut ctrl, _deadline| async move {
                let reply = ctrl.call("server.version", Value::Null).await?;
                Ok(reply["tag"].as_str().unwrap().to_owned())
            },
        )
        .await;

        assert_eq!(outcome.local_error, None);
        let names_and_tags: Vec<(String, String)> = outcome
            .entries
            .into_iter()
            .map(|(s, r)| (s.name, r.unwrap()))
            .collect();
        assert_eq!(
            names_and_tags,
            vec![
                ("local".to_owned(), "local-srv".to_owned()),
                ("a".to_owned(), "alpha".to_owned()),
                ("b".to_owned(), "beta".to_owned()),
            ]
        );

        // When the local server matches a saved address, it is skipped.
        let dup_addr = saved_a.clone();
        let deduped = fan_out(
            servers,
            LocalDiscovery::Optional,
            async move |_excluded| {
                let (ctrl, _events) = Control::connect(&dup_addr, None).await?;
                Ok(Some((dup_addr, ctrl)))
            },
            Instant::now() + Duration::from_secs(5),
            "discovery timed out",
            |_server, mut ctrl, _deadline| async move {
                let reply = ctrl.call("server.version", Value::Null).await?;
                Ok(reply["tag"].as_str().unwrap().to_owned())
            },
        )
        .await;
        let names: Vec<String> = deduped.entries.into_iter().map(|(s, _)| s.name).collect();
        assert_eq!(names, vec!["a".to_owned(), "b".to_owned()]);
    }

    #[tokio::test]
    async fn stream_tracks_pending_names_and_formats_local_errors() {
        let mut required_missing = DiscoveryStream::new(
            Vec::new(),
            LocalDiscovery::Required,
            async |_| Ok(None),
            Instant::now() + Duration::from_secs(1),
            "discovery timed out",
            |_server, _ctrl, _deadline| async { Ok::<(), anyhow::Error>(()) },
        );
        assert_eq!(required_missing.pending_names(), vec!["local".to_owned()]);
        let event = required_missing.next().await.unwrap();
        assert_eq!(event.slot, 0);
        assert_eq!(
            event.outcome.warning_message().as_deref(),
            Some("local: server is not running")
        );
        assert!(required_missing.pending_names().is_empty());

        let mut timed_out = DiscoveryStream::new(
            Vec::new(),
            LocalDiscovery::Optional,
            async |_| {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(None)
            },
            Instant::now() + Duration::from_millis(20),
            "discovery timed out",
            |_server, _ctrl, _deadline| async { Ok::<(), anyhow::Error>(()) },
        );
        let event = timed_out.next().await.unwrap();
        assert_eq!(
            event.outcome.warning_message().as_deref(),
            Some("local server detection timed out")
        );
    }
}
