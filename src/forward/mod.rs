pub mod browser;
pub mod spec;
pub mod store;
pub mod tunnel;

use std::collections::HashSet;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail};
use serde::Serialize;
use tokio::time::{Instant, timeout_at};

use crate::cli::ForwardCommand;
use crate::config::{self, DISCOVERY_TIME, Server, ServerConfig};
use crate::discovery::{LocalDiscovery, NO_SERVER_FOUND, fan_out, probe_local};
use crate::forward::spec::{Direction, Endpoint, ForwardSpec, OpenTarget};
use crate::forward::tunnel::{
    ForwardEntry, ForwardRequest, ForwardState, list_server_forwards, run_foreground,
};
use crate::rex::control::Control;
use crate::rex::proto::ApiError;
use crate::rex::{BlockRef, ServerAddress};
use crate::session;
use crate::text::clean_one_line;
use unicode_width::UnicodeWidthStr;

pub async fn run(server_config: &ServerConfig, cmd: ForwardCommand) -> Result<ExitCode> {
    match cmd {
        ForwardCommand::New {
            session,
            specs,
            verbose,
        } => run_new(server_config, session, specs, verbose).await,
        ForwardCommand::Open {
            session,
            bind,
            port,
            url_only,
            target,
        } => run_open(server_config, session, bind, port, url_only, target).await,
        ForwardCommand::Share {
            session,
            bind,
            port,
            target,
        } => run_share(server_config, session, bind, port, target).await,
        ForwardCommand::SshAgent { session, agent } => {
            run_ssh_agent(server_config, session, agent).await
        }
        ForwardCommand::List {
            session,
            all,
            json,
            quiet,
            short,
        } => {
            run_list(server_config, session, all, json, quiet, short).await?;
            Ok(ExitCode::SUCCESS)
        }
        ForwardCommand::Close {
            session,
            orphaned,
            all,
            ids,
        } => {
            run_close(server_config, session, orphaned, all, ids).await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

async fn run_new(
    server_config: &ServerConfig,
    session_selector: Option<String>,
    specs: Vec<(Direction, String)>,
    verbose: bool,
) -> Result<ExitCode> {
    let mut requests = Vec::with_capacity(specs.len());
    for (direction, raw) in specs {
        let parsed = spec::parse_forward_spec(direction, &raw)?;
        requests.push(ForwardRequest::Spec(parsed));
    }

    let (addr, mut ctrl, events) = server_config.connect().await?;
    let env_session = env::var("REX_SESSION").ok();
    let (session_id, _) = session::resolve_session(
        &mut ctrl,
        session_selector.as_deref(),
        env_session.as_deref(),
    )
    .await?;

    run_foreground(
        addr,
        ctrl,
        events,
        session_id,
        requests,
        verbose,
        |started| {
            if verbose {
                for fwd in started {
                    eprintln!(
                        "forwarding {} -> {} ({})",
                        fwd.bound_listen, fwd.connect_display, fwd.block_id
                    );
                }
            }
        },
    )
    .await
}

pub(crate) fn normalize_detected_host(address: &str) -> String {
    match address {
        "" | "0.0.0.0" | "*" => "127.0.0.1".to_owned(),
        "::" => "::1".to_owned(),
        other => other.to_owned(),
    }
}

async fn run_open(
    server_config: &ServerConfig,
    session_selector: Option<String>,
    bind: Option<String>,
    port: Option<u16>,
    url_only: bool,
    target: String,
) -> Result<ExitCode> {
    let parsed_target = spec::parse_open_target(&target);

    let (addr, mut ctrl, events) = server_config.connect().await?;
    let env_session = env::var("REX_SESSION").ok();
    let (session_id, _) = session::resolve_session(
        &mut ctrl,
        session_selector.as_deref(),
        env_session.as_deref(),
    )
    .await?;

    let (remote_host, remote_port, effective_target) = match parsed_target {
        OpenTarget::Url {
            raw,
            scheme,
            host,
            port,
            path_and_query,
        } => (
            host.clone(),
            port,
            OpenTarget::Url {
                raw,
                scheme,
                host,
                port,
                path_and_query,
            },
        ),
        OpenTarget::HostPort { host, port } => {
            (host.clone(), port, OpenTarget::HostPort { host, port })
        }
        OpenTarget::Block(selector) => {
            session::attach(&mut ctrl, &session_id).await?;
            let view = session::view(&mut ctrl, &session_id).await?;
            let block_id = session::resolve_block(&view, &selector)?;
            let detected =
                session::terminal_ports(&mut ctrl, BlockRef::new(&session_id, &block_id)).await?;
            if detected.status.is_unsupported() {
                bail!("this server does not support terminal port detection");
            }
            if detected.ports.is_empty() {
                bail!("no listening TCP ports detected in block `{selector}`");
            }
            if detected.ports.len() > 1 {
                println!("multiple listening ports in {selector}; specify one:");
                for lp in &detected.ports {
                    let host = normalize_detected_host(&lp.address);
                    match &lp.process_label {
                        Some(proc_label) => println!(
                            "  {}  ({})",
                            spec::format_host_port(&host, lp.port),
                            clean_one_line(proc_label)
                        ),
                        None => println!("  {}", spec::format_host_port(&host, lp.port)),
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }
            let lp = &detected.ports[0];
            let host = normalize_detected_host(&lp.address);
            (
                host.clone(),
                lp.port,
                OpenTarget::HostPort {
                    host,
                    port: lp.port,
                },
            )
        }
    };

    let bind_host = spec::normalize_bind_address(bind.as_deref().unwrap_or("127.0.0.1"));
    let (listen_port, prefer_fallback) = match port {
        Some(explicit) => (explicit, false),
        None => (remote_port, true),
    };
    let forward_spec = ForwardSpec {
        direction: Direction::Local,
        listen: Endpoint::Tcp {
            host: bind_host,
            port: listen_port,
        },
        target: Endpoint::Tcp {
            host: remote_host,
            port: remote_port,
        },
    };
    let request = if prefer_fallback {
        ForwardRequest::LocalPreferPort(forward_spec)
    } else {
        ForwardRequest::Spec(forward_spec)
    };

    run_foreground(
        addr,
        ctrl,
        events,
        session_id,
        vec![request],
        false,
        |started| {
            if let Some(first) = started.first() {
                let url = match split_bound_host_port(&first.bound_listen) {
                    Some((bound_host, bound_port)) => {
                        let display_host = match bound_host.as_str() {
                            "0.0.0.0" => "127.0.0.1",
                            "::" => "::1",
                            other => other,
                        };
                        spec::rewrite_url(&effective_target, display_host, bound_port)
                    }
                    None => first.bound_listen.clone(),
                };
                println!("{url}");
                if !url_only && (url.starts_with("http://") || url.starts_with("https://")) {
                    let browser_env = env::var("BROWSER").ok();
                    if let Err(err) = browser::open_url(&url, browser_env.as_deref()) {
                        eprintln!("zrex forward open: {err:#}");
                    }
                }
            }
        },
    )
    .await
}

async fn run_share(
    server_config: &ServerConfig,
    session_selector: Option<String>,
    bind: Option<String>,
    port: Option<u16>,
    target: String,
) -> Result<ExitCode> {
    let parsed_target = spec::parse_share_target(&target)?;
    let (local_host, local_port) = match &parsed_target {
        OpenTarget::Url { host, port, .. } | OpenTarget::HostPort { host, port } => {
            (host.clone(), *port)
        }
        OpenTarget::Block(_) => {
            bail!("invalid target `{target}`: expected URL, host:port, or port")
        }
    };

    let (addr, mut ctrl, events) = server_config.connect().await?;
    let env_session = env::var("REX_SESSION").ok();
    let (session_id, _) = session::resolve_session(
        &mut ctrl,
        session_selector.as_deref(),
        env_session.as_deref(),
    )
    .await?;

    let wildcard_bind = bind.as_deref().map(str::trim) == Some("*");
    let bind_host = spec::normalize_bind_address(bind.as_deref().unwrap_or("127.0.0.1"));
    let listen_port = port.unwrap_or(0);
    let server_host = resolve_server_host(server_config);

    let forward_spec = ForwardSpec {
        direction: Direction::Remote,
        listen: Endpoint::Tcp {
            host: bind_host,
            port: listen_port,
        },
        target: Endpoint::Tcp {
            host: local_host,
            port: local_port,
        },
    };

    run_foreground(
        addr,
        ctrl,
        events,
        session_id,
        vec![ForwardRequest::Spec(forward_spec)],
        false,
        |started| {
            if let Some(first) = started.first() {
                let output = match split_bound_host_port(&first.bound_listen) {
                    Some((bound_host, bound_port)) => {
                        let display_host =
                            if wildcard_bind || bound_host == "0.0.0.0" || bound_host == "::" {
                                server_host.as_deref().unwrap_or(&bound_host)
                            } else {
                                bound_host.as_str()
                            };
                        match &parsed_target {
                            OpenTarget::Url { .. } => {
                                spec::rewrite_url(&parsed_target, display_host, bound_port)
                            }
                            OpenTarget::HostPort { .. } | OpenTarget::Block(_) => {
                                spec::format_host_port(display_host, bound_port)
                            }
                        }
                    }
                    None => first.bound_listen.clone(),
                };
                println!("{output}");
            }
        },
    )
    .await
}

async fn run_ssh_agent(
    server_config: &ServerConfig,
    session_selector: Option<String>,
    agent: Option<PathBuf>,
) -> Result<ExitCode> {
    let socket_path = agent
        .or_else(|| {
            env::var_os("SSH_AUTH_SOCK")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .ok_or_else(|| anyhow::anyhow!("SSH_AUTH_SOCK is not set; pass --agent PATH"))?;

    let (addr, mut ctrl, events) = server_config.connect().await?;
    let env_session = env::var("REX_SESSION").ok();
    let (session_id, _) = session::resolve_session(
        &mut ctrl,
        session_selector.as_deref(),
        env_session.as_deref(),
    )
    .await?;

    run_foreground(
        addr,
        ctrl,
        events,
        session_id,
        vec![ForwardRequest::SshAgent { socket_path }],
        false,
        |_| {},
    )
    .await
}

async fn run_list(
    server_config: &ServerConfig,
    session_selector: Option<String>,
    all: bool,
    json: bool,
    quiet: bool,
    short: bool,
) -> Result<()> {
    let env_session = env::var("REX_SESSION").ok();
    let session_filter =
        resolve_list_session_filter(session_selector.as_deref(), all, env_session.as_deref());

    let single_server = matches!(
        server_config,
        ServerConfig::Explicit(_) | ServerConfig::Env(_)
    ) || session_selector.is_some();

    let (entries, multi_server) = if single_server {
        let (_addr, mut ctrl, _events) = server_config.connect().await?;
        let entries = list_single_server(&mut ctrl, session_filter.as_deref()).await?;
        (entries, false)
    } else {
        let saved = config::load_saved_servers("forward ls")?;
        if saved.configured == 0 {
            let Some((_addr, mut ctrl, _events)) = Control::connect_local_if_running(&[]).await
            else {
                bail!("{NO_SERVER_FOUND}");
            };
            let entries = list_single_server(&mut ctrl, session_filter.as_deref()).await?;
            (entries, false)
        } else {
            let deadline = Instant::now() + DISCOVERY_TIME;
            let report = collect_multi_forwards(
                saved.servers,
                async |excluded| probe_local(LocalDiscovery::Optional, excluded).await,
                session_filter.clone(),
                deadline,
            )
            .await;
            for warning in report.warnings {
                eprintln!("zrex forward ls: {warning}");
            }
            if report.reachable == 0 {
                bail!("no reachable servers");
            }
            (report.entries, true)
        }
    };

    if json {
        println!("{}", format_list_json(&entries, multi_server)?);
    } else if quiet {
        let out = format_list_quiet(&entries, short);
        if !out.is_empty() {
            println!("{out}");
        }
    } else {
        println!("{}", format_list_table(&entries, multi_server, short));
        if let Some(warning) = orphan_warning(&entries) {
            eprintln!("{warning}");
        }
    }

    Ok(())
}

fn is_method_not_found_err(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<ApiError>()
            .is_some_and(ApiError::is_method_not_found)
    })
}

async fn list_single_server(
    ctrl: &mut Control,
    session_filter: Option<&str>,
) -> Result<Vec<ForwardEntry>> {
    match list_server_forwards(ctrl, None, session_filter).await {
        Ok(entries) => Ok(entries),
        Err(err) if is_method_not_found_err(&err) => {
            bail!("this server does not support port forwarding")
        }
        Err(err) => Err(err),
    }
}

enum ServerForwards {
    Listed(Vec<ForwardEntry>),
    Unsupported,
}

struct MultiForwardReport {
    entries: Vec<ForwardEntry>,
    warnings: Vec<String>,
    reachable: usize,
}

async fn collect_multi_forwards(
    servers: Vec<Server>,
    local_probe: impl AsyncFnOnce(&[ServerAddress]) -> Result<Option<(ServerAddress, Control)>>,
    session_filter: Option<String>,
    deadline: Instant,
) -> MultiForwardReport {
    let outcome = fan_out(
        servers,
        LocalDiscovery::Optional,
        local_probe,
        deadline,
        "listing forwards timed out",
        move |server, mut ctrl, deadline| {
            let filter = session_filter.clone();
            async move {
                match timeout_at(
                    deadline,
                    list_server_forwards(&mut ctrl, Some(&server.name), filter.as_deref()),
                )
                .await
                {
                    Ok(Ok(entries)) => Ok(ServerForwards::Listed(entries)),
                    Ok(Err(err)) if is_method_not_found_err(&err) => {
                        Ok(ServerForwards::Unsupported)
                    }
                    Ok(Err(err)) => Err(err),
                    Err(_) => bail!("listing forwards timed out"),
                }
            }
        },
    )
    .await;

    let mut warnings = Vec::new();
    if let Some(error) = outcome.local_error {
        warnings.push(error);
    }
    let mut entries = Vec::new();
    let mut reachable = 0;
    for (server, result) in outcome.entries {
        match result {
            Ok(ServerForwards::Listed(server_entries)) => {
                reachable += 1;
                entries.extend(server_entries);
            }
            Ok(ServerForwards::Unsupported) => {
                reachable += 1;
                warnings.push(format!(
                    "{}: server does not support port forwarding",
                    clean_one_line(&server.name)
                ));
            }
            Err(error) => warnings.push(format!(
                "{}: {}",
                clean_one_line(&server.name),
                clean_one_line(&format!("{error:#}"))
            )),
        }
    }

    MultiForwardReport {
        entries,
        warnings,
        reachable,
    }
}

async fn run_close(
    server_config: &ServerConfig,
    session_selector: Option<String>,
    orphaned: bool,
    all: bool,
    ids: Vec<String>,
) -> Result<()> {
    let (_addr, mut ctrl, _events) = server_config.connect().await?;
    let env_session = env::var("REX_SESSION").ok();
    let closed = close_with_control(
        &mut ctrl,
        session_selector.as_deref(),
        env_session.as_deref(),
        orphaned,
        all,
        &ids,
    )
    .await?;

    if closed.is_empty() {
        println!("no matching forwards");
    } else {
        for block_id in closed {
            println!("closed {block_id}");
        }
    }
    Ok(())
}

async fn close_with_control(
    ctrl: &mut Control,
    session_selector: Option<&str>,
    env_session: Option<&str>,
    orphaned: bool,
    all: bool,
    ids: &[String],
) -> Result<Vec<String>> {
    let targets: Vec<(String, String)> = if all || orphaned {
        let (session_id, _) = session::resolve_session(ctrl, session_selector, env_session).await?;
        let forwards = list_single_server(ctrl, Some(&session_id)).await?;
        forwards
            .into_iter()
            .filter(|entry| !orphaned || entry.state == ForwardState::Orphaned)
            .map(|entry| (entry.session_id, entry.block_id))
            .collect()
    } else {
        let explicit_session = session_selector
            .filter(|s| !s.is_empty())
            .or_else(|| env_session.filter(|s| !s.is_empty()));
        let forwards = if explicit_session.is_some() {
            let (session_id, _) =
                session::resolve_session(ctrl, session_selector, env_session).await?;
            list_single_server(ctrl, Some(&session_id)).await?
        } else {
            list_single_server(ctrl, None).await?
        };

        let mut resolved = Vec::with_capacity(ids.len());
        let mut seen = HashSet::new();
        for id in ids {
            let matched = resolve_forward_id(&forwards, id)?;
            if seen.insert(matched.block_id.clone()) {
                resolved.push((matched.session_id.clone(), matched.block_id.clone()));
            }
        }
        resolved
    };

    let mut attached = HashSet::new();
    let mut closed = Vec::with_capacity(targets.len());
    for (session_id, block_id) in targets {
        if attached.insert(session_id.clone()) {
            session::attach(ctrl, &session_id).await?;
        }
        session::close_block(ctrl, BlockRef::new(&session_id, &block_id)).await?;
        closed.push(block_id);
    }
    Ok(closed)
}

fn resolve_forward_id<'a>(entries: &'a [ForwardEntry], query: &str) -> Result<&'a ForwardEntry> {
    if let Some(exact) = entries.iter().find(|entry| entry.block_id == query) {
        return Ok(exact);
    }
    if query.len() >= 4 {
        let matches: Vec<&ForwardEntry> = entries
            .iter()
            .filter(|entry| entry.block_id.ends_with(query))
            .collect();
        match matches.as_slice() {
            [only] => return Ok(only),
            [] => {}
            many => {
                let ids: Vec<&str> = many.iter().map(|e| e.block_id.as_str()).collect();
                bail!(
                    "forward ID `{query}` is ambiguous; matches: {}",
                    ids.join(", ")
                );
            }
        }
    }
    bail!("no forward matches `{query}`")
}

fn resolve_list_session_filter(
    explicit: Option<&str>,
    all: bool,
    env_session: Option<&str>,
) -> Option<String> {
    if let Some(session) = explicit.filter(|s| !s.is_empty()) {
        return Some(session.to_owned());
    }
    if all {
        return None;
    }
    env_session.filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(crate) fn short_block_id(block_id: &str) -> &str {
    let suffix = block_id.rsplit_once(':').map_or(block_id, |(_, rest)| rest);
    if suffix.len() <= 6 {
        return suffix;
    }
    let start = suffix.len() - 6;
    if suffix.is_char_boundary(start) {
        &suffix[start..]
    } else {
        suffix
    }
}

fn format_list_quiet(entries: &[ForwardEntry], short: bool) -> String {
    entries
        .iter()
        .map(|entry| {
            if short {
                short_block_id(&entry.block_id)
            } else {
                entry.block_id.as_str()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Serialize)]
struct JsonForwardRow<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<&'a str>,
    session_id: &'a str,
    session: &'a str,
    block_id: &'a str,
    state: &'static str,
    direction: &'static str,
    flavor: &'a str,
    ssh_agent: bool,
    client: Option<&'a str>,
    listen: Option<&'a str>,
    connect: Option<&'a str>,
    connections: u64,
}

fn format_list_json(entries: &[ForwardEntry], multi_server: bool) -> Result<String> {
    let rows: Vec<JsonForwardRow<'_>> = entries
        .iter()
        .map(|entry| JsonForwardRow {
            server: if multi_server {
                entry.server.as_deref()
            } else {
                None
            },
            session_id: &entry.session_id,
            session: &entry.session_label,
            block_id: &entry.block_id,
            state: entry.state.as_str(),
            direction: entry.direction(),
            flavor: entry.flavor.as_str(),
            ssh_agent: entry.ssh_agent,
            client: entry.client.as_deref(),
            listen: entry.listen.as_deref(),
            connect: entry.connect.as_deref(),
            connections: entry.connections,
        })
        .collect();
    Ok(serde_json::to_string_pretty(&rows)?)
}

fn format_list_table(entries: &[ForwardEntry], multi_server: bool, short: bool) -> String {
    if entries.is_empty() {
        return "no forwards".to_owned();
    }

    let mut headers: Vec<&str> = Vec::with_capacity(9);
    if multi_server {
        headers.push("SERVER");
    }
    headers.extend_from_slice(&[
        "SESSION",
        "STATE",
        "ID",
        "DIRECTION",
        "CLIENT",
        "LISTEN",
        "CONNECT",
        "CONNS",
    ]);

    let mut rows: Vec<Vec<String>> = Vec::with_capacity(entries.len() + 1);
    rows.push(headers.into_iter().map(str::to_owned).collect());

    for entry in entries {
        let mut row = Vec::with_capacity(9);
        if multi_server {
            row.push(clean_one_line(entry.server.as_deref().unwrap_or("-")));
        }
        let session_col = if entry.session_label.is_empty() {
            clean_one_line(&entry.session_id)
        } else {
            clean_one_line(&entry.session_label)
        };
        let id_col = if short {
            short_block_id(&entry.block_id).to_owned()
        } else {
            entry.block_id.clone()
        };
        let client_col = entry
            .client
            .as_deref()
            .map(clean_one_line)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_owned());
        let listen_col = entry
            .listen
            .as_deref()
            .map(clean_one_line)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if entry.ssh_agent {
                    "ssh-agent".to_owned()
                } else {
                    "-".to_owned()
                }
            });
        let connect_col = entry
            .connect
            .as_deref()
            .map(clean_one_line)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_owned());

        row.push(session_col);
        row.push(entry.state.as_str().to_owned());
        row.push(id_col);
        row.push(entry.direction().to_owned());
        row.push(client_col);
        row.push(listen_col);
        row.push(connect_col);
        row.push(entry.connections.to_string());
        rows.push(row);
    }

    let col_count = rows[0].len();
    let mut widths = vec![0usize; col_count];
    for row in &rows {
        for (idx, cell) in row.iter().enumerate() {
            widths[idx] = widths[idx].max(cell.width());
        }
    }

    rows.into_iter()
        .map(|row| {
            let mut line = String::new();
            for (idx, cell) in row.into_iter().enumerate() {
                if idx > 0 {
                    line.push_str("  ");
                }
                if idx + 1 == col_count {
                    line.push_str(&cell);
                } else {
                    let pad = widths[idx].saturating_sub(cell.width());
                    line.push_str(&cell);
                    for _ in 0..pad {
                        line.push(' ');
                    }
                }
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn orphan_warning(entries: &[ForwardEntry]) -> Option<String> {
    let count = entries
        .iter()
        .filter(|entry| entry.state == ForwardState::Orphaned)
        .count();
    if count == 0 {
        return None;
    }
    let noun = if count == 1 { "forward" } else { "forwards" };
    Some(format!(
        "warning: {count} orphaned {noun} (close with `zrex forward close --orphaned`)"
    ))
}

fn split_bound_host_port(bound: &str) -> Option<(String, u16)> {
    if let Some(rest) = bound.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let port = rest[end + 1..].strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host.to_owned(), port));
    }
    let (host, port_str) = bound.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    Some((host.to_owned(), port))
}

fn resolve_server_host(server_config: &ServerConfig) -> Option<String> {
    match server_config {
        ServerConfig::Default => Some("127.0.0.1".to_owned()),
        ServerConfig::Explicit(target) | ServerConfig::Env(target) => {
            if config::is_builtin_local(target) {
                return Some("127.0.0.1".to_owned());
            }
            if target.contains("://") {
                return server_host_from_raw(target);
            }
            if let Ok(cfg) = config::load_config()
                && let Some(raw) = cfg.servers.get(target)
            {
                return server_host_from_raw(raw);
            }
            server_host_from_raw(target)
        }
    }
}

fn server_host_from_raw(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("http".to_owned(), trimmed),
    };
    if scheme == "unix" {
        return Some("127.0.0.1".to_owned());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.is_empty() {
        return None;
    }
    if let Some(rest_bracket) = host_port.strip_prefix('[') {
        let end = rest_bracket.find(']')?;
        let host = &rest_bracket[..end];
        return (!host.is_empty()).then(|| host.to_owned());
    }
    let host = host_port.split(':').next().unwrap_or("");
    (!host.is_empty()).then(|| host.to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::rex::test_support::{accept_ws, bind_tcp, handshake_control};

    fn sample_entry(
        server: Option<&str>,
        session_id: &str,
        session_label: &str,
        block_id: &str,
        state: ForwardState,
        flavor: &str,
    ) -> ForwardEntry {
        ForwardEntry {
            server: server.map(str::to_owned),
            session_id: session_id.to_owned(),
            session_label: session_label.to_owned(),
            block_id: block_id.to_owned(),
            state,
            flavor: session::TunnelFlavor::parse(flavor).unwrap(),
            ssh_agent: false,
            client: Some("laptop".to_owned()),
            listen: Some("127.0.0.1:8080".to_owned()),
            connect: Some("localhost:3000".to_owned()),
            connections: 2,
            owned_locally: false,
        }
    }

    #[test]
    fn formats_forward_ls_table_quiet_and_json() {
        let single_entries = vec![
            sample_entry(
                None,
                "session:1",
                "work",
                "block:0123456789abcdef",
                ForwardState::Active,
                "dial",
            ),
            sample_entry(
                None,
                "session:1",
                "work",
                "block:fedcba9876543210",
                ForwardState::Orphaned,
                "listen",
            ),
        ];

        let table_short = format_list_table(&single_entries, false, true);
        assert!(table_short.starts_with("SESSION"));
        assert!(!table_short.contains("SERVER"));
        assert!(table_short.contains("abcdef"));
        assert!(!table_short.contains("block:0123456789abcdef"));
        assert!(table_short.contains("client -> server"));
        assert!(table_short.contains("server -> client"));

        let table_full = format_list_table(&single_entries, false, false);
        assert!(table_full.contains("block:0123456789abcdef"));
        assert!(table_full.contains("block:fedcba9876543210"));

        assert_eq!(format_list_quiet(&single_entries, true), "abcdef\n543210");
        assert_eq!(
            format_list_quiet(&single_entries, false),
            "block:0123456789abcdef\nblock:fedcba9876543210"
        );

        let json_single: Value =
            serde_json::from_str(&format_list_json(&single_entries, false).unwrap()).unwrap();
        let arr = json_single.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert!(arr[0].get("server").is_none());
        assert_eq!(arr[0]["session_id"], "session:1");
        assert_eq!(arr[0]["session"], "work");
        assert_eq!(arr[0]["block_id"], "block:0123456789abcdef");
        assert_eq!(arr[0]["state"], "active");
        assert_eq!(arr[0]["direction"], "client -> server");
        assert_eq!(arr[0]["flavor"], "dial");
        assert_eq!(arr[0]["ssh_agent"], false);
        assert_eq!(arr[0]["client"], "laptop");
        assert_eq!(arr[0]["listen"], "127.0.0.1:8080");
        assert_eq!(arr[0]["connect"], "localhost:3000");
        assert_eq!(arr[0]["connections"], 2);

        let multi_entries = vec![sample_entry(
            Some("office"),
            "session:1",
            "work",
            "block:0123456789abcdef",
            ForwardState::Active,
            "dial",
        )];
        let table_multi = format_list_table(&multi_entries, true, true);
        assert!(table_multi.starts_with("SERVER"));
        assert!(table_multi.contains("office"));

        let json_multi: Value =
            serde_json::from_str(&format_list_json(&multi_entries, true).unwrap()).unwrap();
        assert_eq!(json_multi[0]["server"], "office");

        let warn = orphan_warning(&single_entries).unwrap();
        assert!(warn.contains("1 orphaned forward"));
        assert!(orphan_warning(&multi_entries).is_none());
    }

    #[test]
    fn extracts_server_host_and_resolves_terminal_blocks() {
        assert_eq!(
            server_host_from_raw("ssh://alice@build.example.com:2222/run/rex.sock").as_deref(),
            Some("build.example.com")
        );
        assert_eq!(
            server_host_from_raw("https://office.example:7297").as_deref(),
            Some("office.example")
        );
        assert_eq!(
            server_host_from_raw("unix:///tmp/rex.sock").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            server_host_from_raw("http://[::1]:7297").as_deref(),
            Some("::1")
        );

        let view = json!({
            "active_window_id": "window:1",
            "windows": [{
                "window_id": "window:1",
                "label": "dev",
                "focused_block_id": "block:term1234",
                "layers": [{
                    "blocks": [
                        {"block_id": "block:term1234", "label": "web"},
                        {"block_id": "block:term5678", "label": "api"},
                    ]
                }]
            }]
        });
        assert_eq!(
            session::resolve_block(&view, "web").unwrap(),
            "block:term1234"
        );
        assert_eq!(
            session::resolve_block(&view, "5678").unwrap(),
            "block:term5678"
        );
        assert_eq!(
            session::resolve_block(&view, "block:term5678").unwrap(),
            "block:term5678"
        );
        assert!(session::resolve_block(&view, "missing").is_err());
    }

    #[tokio::test]
    async fn forward_ls_warns_and_continues_on_older_server_without_list_blocks() {
        let (old_listener, old_addr) = bind_tcp().await;
        tokio::spawn(async move {
            while let Ok((stream, _)) = old_listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = accept_ws(stream).await;
                    if handshake_control(&mut ws, None).await.is_none() {
                        return;
                    }
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = req["id"].as_str().unwrap();
                        let reply = match req["method"].as_str().unwrap() {
                            "session.attach_all" => json!({
                                "type": "response",
                                "id": id,
                                "seq": 0,
                                "payload": {"sessions": [{"session_id": "session:old", "label": "legacy"}]}
                            }),
                            "session.list_blocks" => json!({
                                "type": "response",
                                "id": id,
                                "error": {
                                    "code": "method_not_found",
                                    "message": "unknown method session.list_blocks",
                                    "status": 404
                                }
                            }),
                            other => panic!("unexpected method on old server: {other}"),
                        };
                        ws.send(Message::text(reply.to_string())).await.unwrap();
                    }
                });
            }
        });

        let (new_listener, new_addr) = bind_tcp().await;
        tokio::spawn(async move {
            while let Ok((stream, _)) = new_listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = accept_ws(stream).await;
                    if handshake_control(&mut ws, None).await.is_none() {
                        return;
                    }
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = req["id"].as_str().unwrap();
                        let payload = match req["method"].as_str().unwrap() {
                            "session.attach_all" => json!({
                                "sessions": [{"session_id": "session:1", "label": "work"}]
                            }),
                            "session.list_blocks" => json!({
                                "blocks": [{
                                    "block_id": "block:000000abcdef",
                                    "label": "fwd -L 127.0.0.1:8080:localhost:3000",
                                    "creator_name": "com.superlogical.tunnel",
                                    "flavor": "com.superlogical.tunnel.dial",
                                    "placement": "detached",
                                    "owner": "client:1"
                                }]
                            }),
                            "session.list_clients" => json!({
                                "clients": [{
                                    "client_id": "client:1",
                                    "info": {"label": "laptop"},
                                    "connection_state": "connected"
                                }]
                            }),
                            "com.superlogical.tunnel.info" => json!({
                                "flavor": "dial",
                                "target": "localhost:3000",
                                "client_address": "127.0.0.1:8080",
                                "connections": 1
                            }),
                            other => panic!("unexpected method on new server: {other}"),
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

        let report = collect_multi_forwards(
            vec![
                Server {
                    name: "old".to_owned(),
                    address: old_addr,
                },
                Server {
                    name: "new".to_owned(),
                    address: new_addr,
                },
            ],
            async |_| Ok(None),
            None,
            Instant::now() + DISCOVERY_TIME,
        )
        .await;

        assert_eq!(report.reachable, 2);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("old"));
        assert!(report.warnings[0].contains("does not support port forwarding"));
        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].server.as_deref(), Some("new"));
        assert_eq!(report.entries[0].block_id, "block:000000abcdef");
    }

    #[tokio::test]
    async fn forward_close_scopes_all_and_orphaned_to_single_session_and_searches_explicit_ids() {
        let closed_blocks: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let closed_for_server = Arc::clone(&closed_blocks);

        let (listener, addr) = bind_tcp().await;
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let closed = Arc::clone(&closed_for_server);
                tokio::spawn(async move {
                    let mut ws = accept_ws(stream).await;
                    if handshake_control(&mut ws, None).await.is_none() {
                        return;
                    }
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = req["id"].as_str().unwrap();
                        let method = req["method"].as_str().unwrap();
                        let payload = match method {
                            "session.list" | "session.attach_all" => json!({
                                "sessions": [
                                    {"session_id": "session:1", "label": "work"},
                                    {"session_id": "session:2", "label": "ops"}
                                ]
                            }),
                            "session.attach" => json!({}),
                            "session.list_blocks" => {
                                let sid = req["payload"]["session_id"].as_str().unwrap();
                                if sid == "session:1" {
                                    json!({
                                        "blocks": [{
                                            "block_id": "block:aaa1111111",
                                            "label": "fwd 1",
                                            "creator_name": "com.superlogical.tunnel",
                                            "flavor": "com.superlogical.tunnel.dial",
                                            "placement": "detached",
                                            "owner": "client:1"
                                        }]
                                    })
                                } else {
                                    json!({
                                        "blocks": [
                                            {
                                                "block_id": "block:bbb2222222",
                                                "label": "fwd 2",
                                                "creator_name": "com.superlogical.tunnel",
                                                "flavor": "com.superlogical.tunnel.dial",
                                                "placement": "detached"
                                            },
                                            {
                                                "block_id": "block:ccc2222222",
                                                "label": "fwd 3",
                                                "creator_name": "com.superlogical.tunnel",
                                                "flavor": "com.superlogical.tunnel.listen",
                                                "placement": "detached"
                                            }
                                        ]
                                    })
                                }
                            }
                            "session.list_clients" => json!({
                                "clients": [{
                                    "client_id": "client:1",
                                    "info": {"label": "laptop"},
                                    "connection_state": "connected"
                                }]
                            }),
                            "com.superlogical.tunnel.info" => json!({
                                "flavor": "dial",
                                "target": "localhost:3000",
                                "client_address": "127.0.0.1:8080",
                                "connections": 0
                            }),
                            "block.close" => {
                                let sid = req["payload"]["session_id"].as_str().unwrap().to_owned();
                                let bid = req["payload"]["block_id"].as_str().unwrap().to_owned();
                                closed.lock().unwrap().push((sid, bid.clone()));
                                json!({"block_id": bid, "revision": 1})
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

        let (mut ctrl, _events) = Control::connect(&addr, None).await.unwrap();

        // --all and --orphaned require resolving a single session when multiple exist.
        assert!(
            close_with_control(&mut ctrl, None, None, false, true, &[])
                .await
                .is_err()
        );
        assert!(
            close_with_control(&mut ctrl, None, None, true, false, &[])
                .await
                .is_err()
        );

        // Ambiguous suffix across sessions fails.
        let ambiguous =
            close_with_control(&mut ctrl, None, None, false, false, &["222222".to_owned()])
                .await
                .unwrap_err();
        assert!(ambiguous.to_string().contains("ambiguous"));

        // Explicit unique ID resolves across sessions without -s or REX_SESSION.
        let closed_one =
            close_with_control(&mut ctrl, None, None, false, false, &["111111".to_owned()])
                .await
                .unwrap();
        assert_eq!(closed_one, vec!["block:aaa1111111"]);

        // --all with explicit -s closes all forwards in that session.
        let closed_ops = close_with_control(&mut ctrl, Some("ops"), None, false, true, &[])
            .await
            .unwrap();
        assert_eq!(closed_ops, vec!["block:bbb2222222", "block:ccc2222222"]);

        let recorded = closed_blocks.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                ("session:1".to_owned(), "block:aaa1111111".to_owned()),
                ("session:2".to_owned(), "block:bbb2222222".to_owned()),
                ("session:2".to_owned(), "block:ccc2222222".to_owned()),
            ]
        );
    }

    #[test]
    fn format_list_table_aligns_wide_cjk_columns() {
        let entries = vec![
            ForwardEntry {
                server: None,
                session_id: "session:1".to_owned(),
                session_label: "開発".to_owned(),
                block_id: "block:aaa1111111".to_owned(),
                state: ForwardState::Active,
                flavor: crate::session::TunnelFlavor::Dial,
                ssh_agent: false,
                client: None,
                listen: Some("127.0.0.1:8080".to_owned()),
                connect: Some("127.0.0.1:3000".to_owned()),
                connections: 0,
                owned_locally: false,
            },
            ForwardEntry {
                server: None,
                session_id: "session:2".to_owned(),
                session_label: "SESSION".to_owned(),
                block_id: "block:bbb2222222".to_owned(),
                state: ForwardState::Active,
                flavor: crate::session::TunnelFlavor::Dial,
                ssh_agent: false,
                client: None,
                listen: Some("127.0.0.1:8081".to_owned()),
                connect: Some("127.0.0.1:3001".to_owned()),
                connections: 0,
                owned_locally: false,
            },
        ];
        let table = format_list_table(&entries, false, false);
        let lines: Vec<&str> = table.lines().collect();
        // "開発" has width 4, "SESSION" has width 7, so "開発" gets 3 spaces (width 7 total).
        assert!(
            lines[1].starts_with("開発     active"),
            "got {:?}",
            lines[1]
        );
        assert!(
            lines[2].starts_with("SESSION  active"),
            "got {:?}",
            lines[2]
        );
    }
}
