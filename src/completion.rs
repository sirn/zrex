use std::collections::HashSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::time::timeout;

use crate::cli::{Arguments, Subcommand, ValueOption};
use crate::config::{self, DetachKey, ServerConfig};
use crate::forward::{self, tunnel};
use crate::rex::ServerAddress;
use crate::rex::control::Control;
use crate::session;
use crate::text::clean_one_line;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CompletionMode {
    Print,
    Install { dir: Option<PathBuf> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shell {
    Zsh,
    Bash,
    Fish,
}

impl Shell {
    const NAMES: [&str; 3] = ["zsh", "bash", "fish"];

    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "zsh" => Some(Self::Zsh),
            "bash" => Some(Self::Bash),
            "fish" => Some(Self::Fish),
            _ => None,
        }
    }

    pub(crate) fn script(self) -> &'static str {
        match self {
            Self::Zsh => include_str!("../completions/zrex.zsh"),
            Self::Bash => include_str!("../completions/zrex.bash"),
            Self::Fish => include_str!("../completions/zrex.fish"),
        }
    }

    fn filename(self) -> &'static str {
        match self {
            Self::Zsh => "_zrex",
            Self::Bash => "zrex",
            Self::Fish => "zrex.fish",
        }
    }

    fn default_install_dir(self, env: &InstallEnv) -> Result<PathBuf> {
        let dir = match self {
            Self::Bash => env
                .data_home()
                .map(|dir| dir.join("bash-completion/completions")),
            Self::Fish => env.config_home().map(|dir| dir.join("fish/completions")),
            Self::Zsh => env.data_home().map(|dir| dir.join("zsh/site-functions")),
        };
        dir.ok_or_else(|| {
            anyhow::anyhow!(
                "could not determine completion directory (HOME is not set); pass --dir DIR"
            )
        })
    }
}

pub(crate) struct InstallEnv {
    xdg_config_home: Option<OsString>,
    xdg_data_home: Option<OsString>,
    home_dir: Option<PathBuf>,
    fpath: Option<OsString>,
}

impl InstallEnv {
    pub(crate) fn from_env() -> Self {
        Self {
            xdg_config_home: env::var_os("XDG_CONFIG_HOME"),
            xdg_data_home: env::var_os("XDG_DATA_HOME"),
            home_dir: env::home_dir(),
            fpath: env::var_os("FPATH"),
        }
    }

    fn config_home(&self) -> Option<PathBuf> {
        absolute_env_dir(self.xdg_config_home.as_deref())
            .or_else(|| self.home_dir.as_ref().map(|home| home.join(".config")))
    }

    fn data_home(&self) -> Option<PathBuf> {
        absolute_env_dir(self.xdg_data_home.as_deref())
            .or_else(|| self.home_dir.as_ref().map(|home| home.join(".local/share")))
    }

    fn fpath_contains(&self, dir: &Path) -> bool {
        self.fpath
            .as_deref()
            .is_some_and(|raw| env::split_paths(raw).any(|entry| entry == dir))
    }
}

fn absolute_env_dir(raw: Option<&OsStr>) -> Option<PathBuf> {
    raw.map(PathBuf::from).filter(|path| path.is_absolute())
}

pub(crate) fn install_completion(
    shell: Shell,
    dir: Option<&Path>,
    env: &InstallEnv,
) -> Result<String> {
    let target_dir = match dir {
        Some(dir) => dir.to_path_buf(),
        None => shell.default_install_dir(env)?,
    };
    fs::create_dir_all(&target_dir)
        .with_context(|| format!("could not create {}", target_dir.display()))?;
    let target_path = target_dir.join(shell.filename());
    crate::fs_util::write_file_atomic(&target_path, shell.script().as_bytes(), None)?;

    let mut message = format!("installed {}", target_path.display());
    if shell == Shell::Zsh {
        if env.fpath_contains(&target_dir) {
            message.push_str(
                "\nRestart zsh or run `autoload -Uz compinit && compinit` to load the updated completion.",
            );
        } else {
            let dir_display = target_dir.display().to_string();
            let quoted_dir = zsh_quote(&dir_display);
            message.push_str(&format!(
                "\nEnsure {dir_display} is in $fpath before compinit in ~/.zshrc:\n  fpath=({quoted_dir} $fpath)\n  autoload -Uz compinit && compinit"
            ));
        }
    }
    Ok(message)
}

fn zsh_quote(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '-' | '_' | '+' | ':' | '@')
        })
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

const COMPLETION_TIME: Duration = Duration::from_secs(2);
const FORWARD_SUBCOMMANDS: [&str; 6] = ["new", "open", "share", "ssh-agent", "ls", "close"];

#[derive(Debug, PartialEq, Eq)]
enum Completion {
    Commands,
    Shells,
    Servers,
    DetachKeys,
    Sessions,
    ForwardSubcommands,
    ForwardFlags {
        subcommand: Option<String>,
    },
    Forwards {
        session: Option<String>,
    },
    Flags {
        attach: bool,
        detach_key: bool,
        completion: bool,
    },
    Windows {
        session: Option<String>,
    },
    Blocks {
        session: Option<String>,
        window: Option<String>,
    },
    Nothing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwardValueOption {
    Server,
    Session,
    Opaque,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ForwardScan {
    server: Option<String>,
    session: Option<String>,
    subcommand: Option<String>,
    pending: Option<ForwardValueOption>,
    early_command: bool,
}

fn forward_args_slice(words: &[String]) -> Option<&[String]> {
    let mut idx = 0;
    while idx < words.len() {
        match words[idx].as_str() {
            "-h" | "--help" | "-V" | "--version" => return None,
            "-S" | "--server" | "-w" | "--window" | "-b" | "--block" | "-d" | "--detach-key"
            | "--dir" => {
                idx += 2;
            }
            "--install" => {
                idx += 1;
            }
            other => {
                return (Subcommand::parse(other) == Some(Subcommand::Forward))
                    .then(|| &words[idx + 1..]);
            }
        }
    }
    None
}

fn scan_forward_args(args: &[String], initial_server: Option<&str>) -> ForwardScan {
    let mut scan = ForwardScan {
        server: initial_server.map(str::to_owned),
        ..ForwardScan::default()
    };
    for arg in args {
        if let Some(option) = scan.pending.take() {
            match option {
                ForwardValueOption::Server => scan.server = Some(arg.clone()),
                ForwardValueOption::Session => scan.session = Some(arg.clone()),
                ForwardValueOption::Opaque => {}
            }
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" | "-V" | "--version" => {
                scan.early_command = true;
                break;
            }
            "-S" | "--server" => scan.pending = Some(ForwardValueOption::Server),
            "-s" | "--session" if scan.subcommand.is_some() => {
                scan.pending = Some(ForwardValueOption::Session);
            }
            "-L" | "--local" | "-R" | "--remote" if scan.subcommand.as_deref() == Some("new") => {
                scan.pending = Some(ForwardValueOption::Opaque);
            }
            "-b" | "--bind" | "-p" | "--port"
                if matches!(scan.subcommand.as_deref(), Some("open" | "share")) =>
            {
                scan.pending = Some(ForwardValueOption::Opaque);
            }
            "--agent" if scan.subcommand.as_deref() == Some("ssh-agent") => {
                scan.pending = Some(ForwardValueOption::Opaque);
            }
            _ if arg.starts_with('-') => {}
            _ if scan.subcommand.is_none() => scan.subcommand = Some(arg.clone()),
            _ => {}
        }
    }
    scan
}

fn forward_completion_context(current: &str, scan: &ForwardScan) -> Completion {
    if scan.early_command {
        return Completion::Nothing;
    }
    match scan.pending {
        Some(ForwardValueOption::Server) => return Completion::Servers,
        Some(ForwardValueOption::Session) => return Completion::Sessions,
        Some(ForwardValueOption::Opaque) => return Completion::Nothing,
        None => {}
    }
    if current.starts_with('-') {
        return Completion::ForwardFlags {
            subcommand: scan.subcommand.clone(),
        };
    }
    match scan.subcommand.as_deref() {
        None => Completion::ForwardSubcommands,
        Some("close") => Completion::Forwards {
            session: scan.session.clone(),
        },
        Some("new" | "open" | "share" | "ssh-agent" | "ls") => Completion::ForwardFlags {
            subcommand: scan.subcommand.clone(),
        },
        Some(_) => Completion::Nothing,
    }
}

fn completion_context(current: &str, parsed: &Arguments, words: &[String]) -> Completion {
    if parsed.early_command.is_some() {
        return Completion::Nothing;
    }
    match parsed.pending {
        Some(ValueOption::Server) => return Completion::Servers,
        Some(ValueOption::DetachKey) => return Completion::DetachKeys,
        Some(ValueOption::Dir) => return Completion::Nothing,
        Some(ValueOption::Window) => {
            return Completion::Windows {
                session: parsed.target.clone(),
            };
        }
        Some(ValueOption::Block) => {
            return Completion::Blocks {
                session: parsed.target.clone(),
                window: parsed.window.clone(),
            };
        }
        None => {}
    }
    let subcommand = parsed.command.as_deref().map(Subcommand::parse);
    let attach = matches!(subcommand, Some(Some(Subcommand::Attach)));
    let detach_key = matches!(
        subcommand,
        None | Some(Some(Subcommand::Attach | Subcommand::Pick))
    );
    let completion = matches!(subcommand, Some(Some(Subcommand::Completion)));
    if !matches!(subcommand, Some(Some(Subcommand::Forward))) && current.starts_with('-') {
        return Completion::Flags {
            attach,
            detach_key,
            completion,
        };
    }
    match subcommand {
        None => Completion::Commands,
        Some(Some(Subcommand::Forward)) => {
            let forward_args = forward_args_slice(words).unwrap_or(&[]);
            let scan = scan_forward_args(forward_args, parsed.server.as_deref());
            forward_completion_context(current, &scan)
        }
        Some(Some(Subcommand::Completion)) if parsed.target.is_none() => Completion::Shells,
        Some(Some(Subcommand::Attach | Subcommand::Kill)) if parsed.target.is_none() => {
            Completion::Sessions
        }
        Some(Some(Subcommand::Attach)) => Completion::Flags {
            attach: true,
            detach_key: true,
            completion: false,
        },
        Some(Some(Subcommand::Pick)) => Completion::Flags {
            attach: false,
            detach_key: true,
            completion: false,
        },
        Some(Some(Subcommand::Completion)) => Completion::Flags {
            attach: false,
            detach_key: false,
            completion: true,
        },
        Some(Some(Subcommand::Kill | Subcommand::List)) => Completion::Flags {
            attach: false,
            detach_key: false,
            completion: false,
        },
        Some(None) => Completion::Nothing,
    }
}

/// The shell passes the word being completed first, then the words before it.
pub(crate) async fn complete(mut args: impl Iterator<Item = String>) {
    let Some(current) = args.next() else {
        return;
    };
    let words: Vec<String> = args.collect();
    for candidate in complete_candidates(&current, &words, env::var("REX_SERVER").ok()).await {
        println!("{candidate}");
    }
}

async fn complete_candidates(
    current: &str,
    words: &[String],
    env_server: Option<String>,
) -> Vec<String> {
    let Ok(parsed) = Arguments::scan(words.iter().cloned()) else {
        return Vec::new();
    };
    let effective_server =
        if parsed.command.as_deref().and_then(Subcommand::parse) == Some(Subcommand::Forward) {
            let forward_args = forward_args_slice(words).unwrap_or(&[]);
            scan_forward_args(forward_args, parsed.server.as_deref()).server
        } else {
            parsed.server.clone()
        };
    let candidates = match completion_context(current, &parsed, words) {
        Completion::Nothing => return Vec::new(),
        Completion::Commands => Subcommand::COMPLETION_NAMES
            .into_iter()
            .map(str::to_owned)
            .collect(),
        Completion::Shells => Shell::NAMES.into_iter().map(str::to_owned).collect(),
        Completion::Servers => server_candidates().await,
        Completion::DetachKeys => DetachKey::COMPLETION_CANDIDATES
            .into_iter()
            .map(str::to_owned)
            .collect(),
        Completion::ForwardSubcommands => {
            FORWARD_SUBCOMMANDS.into_iter().map(str::to_owned).collect()
        }
        Completion::ForwardFlags { subcommand } => forward_flags(subcommand.as_deref()),
        Completion::Flags {
            attach,
            detach_key,
            completion,
        } => flags(attach, detach_key, completion),
        context => {
            let server_config = ServerConfig::from_sources(effective_server, env_server);
            let Ok(Some(candidates)) = timeout(COMPLETION_TIME, async {
                let (mut ctrl, _events) = match server_config {
                    ServerConfig::Default => {
                        let (_addr, ctrl, events) = Control::connect_local_if_running(&[]).await?;
                        (ctrl, events)
                    }
                    other => {
                        let (_addr, ctrl, events) = other.connect().await.ok()?;
                        (ctrl, events)
                    }
                };
                Some(match context {
                    Completion::Sessions => session_candidates(&mut ctrl).await,
                    Completion::Forwards { session } => {
                        forward_candidates(&mut ctrl, session.as_deref()).await
                    }
                    Completion::Windows { session } => {
                        window_candidates(&mut ctrl, session.as_deref()).await
                    }
                    Completion::Blocks { session, window } => {
                        block_candidates(&mut ctrl, session.as_deref(), window.as_deref()).await
                    }
                    _ => unreachable!(),
                })
            })
            .await
            else {
                return Vec::new();
            };
            candidates
        }
    };
    filter_completion_candidates(candidates, current)
}

fn filter_completion_candidates(candidates: Vec<String>, current: &str) -> Vec<String> {
    let prefix = current.to_lowercase();
    sanitize_candidates(candidates)
        .into_iter()
        .filter(|candidate| {
            let value = candidate.split('\t').next().unwrap_or(candidate);
            value.to_lowercase().starts_with(&prefix)
        })
        .collect()
}

fn forward_flags(subcommand: Option<&str>) -> Vec<String> {
    let mut flags: Vec<String> = ["-S", "--server", "-h", "--help", "-V", "--version"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    match subcommand {
        Some("new") => {
            flags.extend(
                [
                    "-s",
                    "--session",
                    "-L",
                    "--local",
                    "-R",
                    "--remote",
                    "-v",
                    "--verbose",
                ]
                .map(str::to_owned),
            );
        }
        Some("open") => {
            flags.extend(
                [
                    "-s",
                    "--session",
                    "-b",
                    "--bind",
                    "-p",
                    "--port",
                    "--url-only",
                ]
                .map(str::to_owned),
            );
        }
        Some("share") => {
            flags.extend(["-s", "--session", "-b", "--bind", "-p", "--port"].map(str::to_owned));
        }
        Some("ssh-agent") => {
            flags.extend(["-s", "--session", "--agent"].map(str::to_owned));
        }
        Some("ls") => {
            flags.extend(
                [
                    "-s",
                    "--session",
                    "-A",
                    "--all",
                    "--json",
                    "-q",
                    "--quiet",
                    "--short",
                    "--short=false",
                ]
                .map(str::to_owned),
            );
        }
        Some("close") => {
            flags.extend(["-s", "--session", "--orphaned", "--all"].map(str::to_owned));
        }
        _ => {}
    }
    flags
}

fn flags(attach: bool, detach_key: bool, completion: bool) -> Vec<String> {
    let mut flags: Vec<String> = if completion {
        ["--install", "--dir", "-h", "--help", "-V", "--version"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    } else {
        ["-S", "--server", "-h", "--help", "-V", "--version"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    };
    if detach_key {
        flags.extend(["-d", "--detach-key"].map(str::to_owned));
    }
    if attach {
        flags.extend(["-w", "--window", "-b", "--block"].map(str::to_owned));
    }
    flags
}

async fn server_candidates() -> Vec<String> {
    let config = config::load_config().unwrap_or_default();
    let local = timeout(COMPLETION_TIME, Control::connect_local_if_running(&[]))
        .await
        .ok()
        .flatten()
        .map(|(address, _, _)| address);
    server_candidates_from(&config, local.as_ref())
}

fn server_candidates_from(config: &config::Config, local: Option<&ServerAddress>) -> Vec<String> {
    let mut candidates = Vec::with_capacity(config.servers.len() + 1);
    let has_local_addr = local.is_some_and(|local_addr| {
        config
            .servers
            .iter()
            .filter(|(name, _)| !config::is_builtin_local(name))
            .filter_map(|(_, raw)| raw.parse::<ServerAddress>().ok())
            .any(|addr| &addr == local_addr)
    });
    if local.is_some() && !has_local_addr {
        candidates.push("local".to_owned());
    }
    candidates.extend(
        config
            .servers
            .keys()
            .filter(|name| !config::is_builtin_local(name))
            .cloned(),
    );
    sanitize_candidates(candidates)
}

async fn session_candidates(ctrl: &mut Control) -> Vec<String> {
    let Ok(sessions) = session::list(ctrl).await else {
        return Vec::new();
    };
    session_candidates_from(&sessions)
}

fn session_candidates_from(sessions: &[Value]) -> Vec<String> {
    sanitize_candidates(
        sessions
            .iter()
            .map(|session| session::label_of(session).to_owned()),
    )
}

async fn view_for(ctrl: &mut Control, target: Option<&str>) -> Option<Value> {
    let sessions = session::list_all(ctrl).await.ok()?;
    let session = session::select_session(&sessions, target)?;
    session::view(ctrl, &session::id_of(session)).await.ok()
}

async fn window_candidates(ctrl: &mut Control, target: Option<&str>) -> Vec<String> {
    let Some(view) = view_for(ctrl, target).await else {
        return Vec::new();
    };
    window_candidates_from(&view)
}

fn window_candidates_from(view: &Value) -> Vec<String> {
    let mut candidates = Vec::new();
    for (number, window) in session::windows(view).into_iter().enumerate() {
        let number = number + 1;
        candidates.push(number.to_string());
        candidates.push(window.label);
        if window.blocks.len() > 1 {
            for block in 1..=window.blocks.len() {
                candidates.push(format!("{number}.{block}"));
            }
        }
    }
    sanitize_candidates(candidates)
}

async fn block_candidates(
    ctrl: &mut Control,
    target: Option<&str>,
    window_selector: Option<&str>,
) -> Vec<String> {
    let Some(view) = view_for(ctrl, target).await else {
        return Vec::new();
    };
    block_candidates_from(&view, window_selector)
}

fn block_candidates_from(view: &Value, window_selector: Option<&str>) -> Vec<String> {
    // Completion runs after an explicit --block flag, so a dotted window
    // label must resolve as-is, just as it will when the command runs.
    let windows = session::windows(view);
    let Some(window) = session::select_window(view, &windows, window_selector) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for (number, block) in window.blocks.iter().enumerate() {
        candidates.push((number + 1).to_string());
        candidates.push(block.label.clone());
    }
    sanitize_candidates(candidates)
}

async fn forward_candidates(ctrl: &mut Control, session_filter: Option<&str>) -> Vec<String> {
    let Ok(entries) = tunnel::list_server_forwards(ctrl, None, session_filter).await else {
        return Vec::new();
    };
    forward_candidates_from(&entries)
}

fn forward_candidates_from(entries: &[tunnel::ForwardEntry]) -> Vec<String> {
    sanitize_candidates(entries.iter().map(|entry| {
        let id = forward::short_block_id(&entry.block_id);
        let listen = entry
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
        let connect = entry
            .connect
            .as_deref()
            .map(clean_one_line)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_owned());
        format!("{id}\t{} {listen} -> {connect}", entry.direction())
    }))
}

fn sanitize_candidates(items: impl IntoIterator<Item = String>) -> Vec<String> {
    dedupe(
        items
            .into_iter()
            .filter_map(|item| sanitize_candidate(&item))
            .collect(),
    )
}

fn sanitize_candidate(item: &str) -> Option<String> {
    if let Some((value, desc)) = item.split_once('\t') {
        let value = clean_one_line(value);
        if value.is_empty() {
            return None;
        }
        let desc = clean_one_line(desc);
        if desc.is_empty() {
            Some(value)
        } else {
            Some(format!("{value}\t{desc}"))
        }
    } else {
        let value = clean_one_line(item);
        (!value.is_empty()).then_some(value)
    }
}

fn dedupe(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use super::*;
    use crate::cli::parse_args;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn completion_uses_the_last_server_and_consumes_flag_values() {
        let words = args(&[
            "--server",
            "http://first",
            "attach",
            "--window",
            "--server",
            "-S",
            "https://last",
            "--block",
            "--window",
        ]);
        let parsed = Arguments::scan(words.clone()).unwrap();
        assert_eq!(
            completion_context("", &parsed, &words),
            Completion::Sessions
        );
        assert_eq!(parsed.server.as_deref(), Some("https://last"));
        assert_eq!(
            ServerConfig::from_sources(parsed.server, None),
            parse_args(words, None).unwrap().0
        );

        let words = args(&["attach", "--window", "--server"]);
        let parsed = Arguments::scan(words.clone()).unwrap();
        assert_eq!(parsed.server, None);
        assert_eq!(
            completion_context("", &parsed, &words),
            Completion::Sessions
        );
    }

    #[test]
    fn chooses_completion_from_the_words_so_far() {
        fn completion_context(current: &str, words: &[String]) -> Completion {
            super::completion_context(
                current,
                &Arguments::scan(words.iter().cloned()).unwrap(),
                words,
            )
        }
        assert_eq!(completion_context("", &[]), Completion::Commands);
        assert_eq!(completion_context("", &args(&["a"])), Completion::Sessions);
        assert_eq!(
            completion_context("", &args(&["kill"])),
            Completion::Sessions
        );
        assert_eq!(
            completion_context("", &args(&["a", "work", "-w"])),
            Completion::Windows {
                session: Some("work".to_owned())
            }
        );
        assert_eq!(
            completion_context("", &args(&["a", "work", "-w", "1", "-b"])),
            Completion::Blocks {
                session: Some("work".to_owned()),
                window: Some("1".to_owned())
            }
        );
        assert_eq!(
            completion_context("--w", &args(&["a", "work"])),
            Completion::Flags {
                attach: true,
                detach_key: true,
                completion: false,
            }
        );
        assert_eq!(
            completion_context("--server", &[]),
            Completion::Flags {
                attach: false,
                detach_key: true,
                completion: false,
            }
        );
        assert_eq!(
            completion_context("-", &[]),
            Completion::Flags {
                attach: false,
                detach_key: true,
                completion: false,
            }
        );
        assert_eq!(
            completion_context("-", &args(&["a"])),
            Completion::Flags {
                attach: true,
                detach_key: true,
                completion: false,
            }
        );
        assert_eq!(
            completion_context("-", &args(&["a", "work", "-w"])),
            Completion::Windows {
                session: Some("work".to_owned())
            }
        );
        assert_eq!(
            completion_context("", &args(&["completion"])),
            Completion::Shells
        );
        assert_eq!(
            completion_context("z", &args(&["completion"])),
            Completion::Shells
        );
        assert_eq!(
            completion_context("-", &args(&["completion"])),
            Completion::Flags {
                attach: false,
                detach_key: false,
                completion: true,
            }
        );
        assert_eq!(
            completion_context("", &args(&["completion", "zsh"])),
            Completion::Flags {
                attach: false,
                detach_key: false,
                completion: true,
            }
        );
        assert_eq!(
            completion_context("", &args(&["completion", "zsh", "--install", "--dir"])),
            Completion::Nothing
        );
        assert_eq!(
            completion_context("", &args(&["--server", "http://example.com"])),
            Completion::Commands
        );
        assert_eq!(
            completion_context("", &args(&["--server", "http://example.com", "a"])),
            Completion::Sessions
        );
        assert_eq!(
            completion_context("", &args(&["--server"])),
            Completion::Servers
        );
        assert_eq!(completion_context("", &args(&["-S"])), Completion::Servers);
        assert_eq!(
            completion_context("", &args(&["ls", "-S"])),
            Completion::Servers
        );
        assert_eq!(
            completion_context("", &args(&["--detach-key"])),
            Completion::DetachKeys
        );
        assert_eq!(
            completion_context("", &args(&["a", "-d"])),
            Completion::DetachKeys
        );
        assert_eq!(
            completion_context("", &args(&["p"])),
            Completion::Flags {
                attach: false,
                detach_key: true,
                completion: false,
            }
        );
        assert_eq!(
            completion_context("", &args(&["pick"])),
            Completion::Flags {
                attach: false,
                detach_key: true,
                completion: false,
            }
        );
        assert!(Subcommand::COMPLETION_NAMES.contains(&"p"));
        assert!(Subcommand::COMPLETION_NAMES.contains(&"pick"));
        assert!(Subcommand::COMPLETION_NAMES.contains(&"forward"));
        assert!(Subcommand::COMPLETION_NAMES.contains(&"fwd"));
        assert_eq!(
            completion_context("", &args(&["forward"])),
            Completion::ForwardSubcommands
        );
        assert_eq!(
            completion_context("", &args(&["fwd"])),
            Completion::ForwardSubcommands
        );
        assert_eq!(
            completion_context("", &args(&["forward", "new", "-s"])),
            Completion::Sessions
        );
        assert_eq!(
            completion_context("", &args(&["fwd", "ls", "--session"])),
            Completion::Sessions
        );
        assert_eq!(
            completion_context("", &args(&["forward", "close"])),
            Completion::Forwards { session: None }
        );
        assert_eq!(
            completion_context("", &args(&["forward", "close", "-s", "work"])),
            Completion::Forwards {
                session: Some("work".to_owned()),
            }
        );
        assert_eq!(
            completion_context("-", &args(&["forward", "new"])),
            Completion::ForwardFlags {
                subcommand: Some("new".to_owned()),
            }
        );
        assert_eq!(
            completion_context("", &args(&["forward", "open", "-S"])),
            Completion::Servers
        );
        assert_eq!(
            completion_context("", &args(&["forward", "new", "-L"])),
            Completion::Nothing
        );
        assert!(flags(false, false, true).contains(&"--install".to_owned()));
        assert!(flags(false, false, true).contains(&"--dir".to_owned()));
        assert!(!flags(false, false, false).contains(&"--install".to_owned()));
        assert!(!flags(false, false, false).contains(&"--dir".to_owned()));
    }

    #[test]
    fn suggests_saved_server_names_and_running_local_for_server_completion() {
        let mut config = config::Config::default();
        config
            .servers
            .insert("mac".to_owned(), "https://mac.tail.ts.net".to_owned());
        config
            .servers
            .insert("office".to_owned(), "https://office.example".to_owned());

        assert_eq!(server_candidates_from(&config, None), vec!["mac", "office"]);

        let local: ServerAddress = "http://127.0.0.1:7297".parse().unwrap();
        assert_eq!(
            server_candidates_from(&config, Some(&local)),
            vec!["local", "mac", "office"]
        );

        // An ignored reserved `local` entry in config.toml must neither appear
        // when local is absent nor hide the built-in `local` candidate when it
        // points to the running local server address.
        let mut with_reserved = config.clone();
        with_reserved
            .servers
            .insert("LOCAL".to_owned(), "http://127.0.0.1:7297".to_owned());
        assert_eq!(
            server_candidates_from(&with_reserved, None),
            vec!["mac", "office"]
        );
        assert_eq!(
            server_candidates_from(&with_reserved, Some(&local)),
            vec!["local", "mac", "office"]
        );

        // Deduplicate local when a saved server already points to it.
        config
            .servers
            .insert("this-box".to_owned(), "http://127.0.0.1:7297".to_owned());
        assert_eq!(
            server_candidates_from(&config, Some(&local)),
            vec!["mac", "office", "this-box"]
        );
    }

    #[test]
    fn completion_candidates_sanitize_control_chars_and_newlines() {
        let sessions = vec![
            json!({"session_id": "s1", "label": "work\x1b[31m\n"}),
            json!({"session_id": "s2", "label": "\x07\n\t"}),
            json!({"session_id": "s3", "label": "work [31m"}),
            json!({"session_id": "s4", "label": "play\r\nbox"}),
        ];
        assert_eq!(
            session_candidates_from(&sessions),
            vec!["work [31m", "play  box"]
        );

        let view = json!({
            "windows": [
                {
                    "window_id": "w1",
                    "label": "build\n\x1b[2J",
                    "layers": [{
                        "blocks": [
                            {"block_id": "b1", "label": "pane\x07\none"},
                            {"block_id": "b2", "label": "\x1b\n\t"},
                        ]
                    }]
                },
                {
                    "window_id": "w2",
                    "label": "\x07\n",
                    "layers": [{"blocks": [{"block_id": "b3", "label": "ok"}]}]
                }
            ]
        });
        assert_eq!(
            window_candidates_from(&view),
            vec!["1", "build  [2J", "1.1", "1.2", "2"]
        );
        assert_eq!(
            block_candidates_from(&view, Some("1")),
            vec!["1", "pane  one", "2"]
        );

        let mut config = config::Config::default();
        config
            .servers
            .insert("lab\n\x1b[31m".to_owned(), "https://lab.example".to_owned());
        config
            .servers
            .insert("\x07\t\n".to_owned(), "https://empty.example".to_owned());
        assert_eq!(server_candidates_from(&config, None), vec!["lab  [31m"]);

        assert_eq!(
            filter_completion_candidates(
                vec![
                    "alpha\x1b[31m\n".to_owned(),
                    "\x07\n".to_owned(),
                    "alpha [31m".to_owned(),
                    "beta".to_owned(),
                ],
                "al",
            ),
            vec!["alpha [31m"]
        );
    }

    #[test]
    fn embedded_completion_scripts_are_non_empty_and_use_complete_backend() {
        for name in Shell::NAMES {
            let shell = Shell::parse(name).unwrap_or_else(|| panic!("unknown shell {name}"));
            let script = shell.script();
            assert!(!script.trim().is_empty(), "{name} script must not be empty");
            assert!(
                script.contains("__complete"),
                "{name} script must call `__complete`"
            );
            match shell {
                Shell::Zsh => {
                    assert!(script.starts_with("#compdef zrex\n"));
                    assert!(script.contains("funcstack[1]"));
                    assert!(script.contains("compdef _zrex zrex"));
                }
                Shell::Bash => {
                    assert!(script.contains("_zrex_complete()"));
                    assert!(script.contains("complete -F _zrex_complete zrex"));
                }
                Shell::Fish => {
                    assert!(script.contains("function __zrex_complete"));
                    assert!(script.contains("complete -c zrex"));
                }
            }
        }
    }

    #[test]
    fn completion_names_stay_in_sync_with_parsers() {
        let mut seen_subcommands = HashSet::new();
        let mut covered_variants = Vec::new();
        for name in Subcommand::COMPLETION_NAMES {
            assert!(
                seen_subcommands.insert(name),
                "duplicate subcommand completion name `{name}`"
            );
            let parsed = Subcommand::parse(name)
                .unwrap_or_else(|| panic!("COMPLETION_NAMES entry `{name}` does not parse"));
            covered_variants.push(parsed);
        }
        // Exhaustively verify every Subcommand variant appears in COMPLETION_NAMES.
        for variant in [
            Subcommand::List,
            Subcommand::Pick,
            Subcommand::Attach,
            Subcommand::Forward,
            Subcommand::Kill,
            Subcommand::Completion,
        ] {
            match variant {
                Subcommand::List
                | Subcommand::Pick
                | Subcommand::Attach
                | Subcommand::Forward
                | Subcommand::Kill
                | Subcommand::Completion => {
                    assert!(
                        covered_variants.contains(&variant),
                        "Subcommand::{variant:?} missing from COMPLETION_NAMES"
                    );
                }
            }
        }

        let mut seen_shells = HashSet::new();
        let mut covered_shells = Vec::new();
        for name in Shell::NAMES {
            assert!(seen_shells.insert(name), "duplicate shell name `{name}`");
            let parsed = Shell::parse(name)
                .unwrap_or_else(|| panic!("Shell::NAMES entry `{name}` does not parse"));
            covered_shells.push(parsed);
        }
        for variant in [Shell::Zsh, Shell::Bash, Shell::Fish] {
            match variant {
                Shell::Zsh | Shell::Bash | Shell::Fish => {
                    assert!(
                        covered_shells.contains(&variant),
                        "Shell::{variant:?} missing from Shell::NAMES"
                    );
                }
            }
        }
    }

    #[test]
    fn completion_install_resolves_xdg_and_home_paths() {
        let home_only = InstallEnv {
            xdg_config_home: None,
            xdg_data_home: None,
            home_dir: Some(PathBuf::from("/home/alice")),
            fpath: None,
        };
        assert_eq!(
            Shell::Bash.default_install_dir(&home_only).unwrap(),
            PathBuf::from("/home/alice/.local/share/bash-completion/completions")
        );
        assert_eq!(
            Shell::Fish.default_install_dir(&home_only).unwrap(),
            PathBuf::from("/home/alice/.config/fish/completions")
        );
        assert_eq!(
            Shell::Zsh.default_install_dir(&home_only).unwrap(),
            PathBuf::from("/home/alice/.local/share/zsh/site-functions")
        );

        let with_xdg = InstallEnv {
            xdg_config_home: Some(OsString::from("/xdg/config")),
            xdg_data_home: Some(OsString::from("/xdg/data")),
            home_dir: Some(PathBuf::from("/home/alice")),
            fpath: None,
        };
        assert_eq!(
            Shell::Bash.default_install_dir(&with_xdg).unwrap(),
            PathBuf::from("/xdg/data/bash-completion/completions")
        );
        assert_eq!(
            Shell::Fish.default_install_dir(&with_xdg).unwrap(),
            PathBuf::from("/xdg/config/fish/completions")
        );
        assert_eq!(
            Shell::Zsh.default_install_dir(&with_xdg).unwrap(),
            PathBuf::from("/xdg/data/zsh/site-functions")
        );

        // Relative XDG vars are ignored per XDG Base Directory Specification.
        let relative_xdg = InstallEnv {
            xdg_config_home: Some(OsString::from("relative/config")),
            xdg_data_home: Some(OsString::from("relative/data")),
            home_dir: Some(PathBuf::from("/home/alice")),
            fpath: None,
        };
        assert_eq!(
            Shell::Bash.default_install_dir(&relative_xdg).unwrap(),
            PathBuf::from("/home/alice/.local/share/bash-completion/completions")
        );
        assert_eq!(
            Shell::Fish.default_install_dir(&relative_xdg).unwrap(),
            PathBuf::from("/home/alice/.config/fish/completions")
        );

        let missing = InstallEnv {
            xdg_config_home: None,
            xdg_data_home: None,
            home_dir: None,
            fpath: None,
        };
        for shell in [Shell::Zsh, Shell::Bash, Shell::Fish] {
            let err = shell.default_install_dir(&missing).unwrap_err();
            assert!(err.to_string().contains("--dir"));
        }
    }

    #[test]
    fn install_completion_writes_files_and_prints_zsh_hints() {
        static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);
        let root = env::temp_dir().join(format!(
            "zrex-completion-test-{}-{}",
            std::process::id(),
            NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);

        let install_env = InstallEnv {
            xdg_config_home: Some(root.join("cfg").into_os_string()),
            xdg_data_home: Some(root.join("data").into_os_string()),
            home_dir: Some(root.join("home")),
            fpath: None,
        };

        // Bash default install.
        let bash_msg = install_completion(Shell::Bash, None, &install_env).unwrap();
        let bash_path = root.join("data/bash-completion/completions/zrex");
        assert_eq!(bash_msg, format!("installed {}", bash_path.display()));
        assert_eq!(
            fs::read_to_string(&bash_path).unwrap(),
            Shell::Bash.script()
        );

        // Fish default install.
        let fish_msg = install_completion(Shell::Fish, None, &install_env).unwrap();
        let fish_path = root.join("cfg/fish/completions/zrex.fish");
        assert_eq!(fish_msg, format!("installed {}", fish_path.display()));
        assert_eq!(
            fs::read_to_string(&fish_path).unwrap(),
            Shell::Fish.script()
        );

        // Zsh default install without FPATH prints fpath + compinit hint.
        let zsh_msg = install_completion(Shell::Zsh, None, &install_env).unwrap();
        let zsh_dir = root.join("data/zsh/site-functions");
        let zsh_path = zsh_dir.join("_zrex");
        assert!(zsh_msg.starts_with(&format!("installed {}", zsh_path.display())));
        assert!(zsh_msg.contains("fpath=("));
        assert!(zsh_msg.contains("autoload -Uz compinit && compinit"));
        assert_eq!(fs::read_to_string(&zsh_path).unwrap(), Shell::Zsh.script());

        // Zsh install into a directory already on FPATH prints the shorter reload hint.
        let custom_dir = root.join("custom dir/o'neil");
        let zsh_with_fpath = InstallEnv {
            xdg_config_home: None,
            xdg_data_home: None,
            home_dir: None,
            fpath: Some(custom_dir.clone().into_os_string()),
        };
        let fpath_msg = install_completion(Shell::Zsh, Some(&custom_dir), &zsh_with_fpath).unwrap();
        assert!(fpath_msg.contains("Restart zsh or run `autoload -Uz compinit && compinit`"));
        assert!(!fpath_msg.contains("fpath=("));
        assert_eq!(
            fs::read_to_string(custom_dir.join("_zrex")).unwrap(),
            Shell::Zsh.script()
        );

        // Zsh install into a spaced/quoted directory not on FPATH quotes the path in fpath=(...).
        let quoted_msg = install_completion(Shell::Zsh, Some(&custom_dir), &install_env).unwrap();
        let expected_quoted = zsh_quote(&custom_dir.display().to_string());
        assert!(expected_quoted.starts_with('\''));
        assert!(expected_quoted.contains("o'\\''neil"));
        assert!(quoted_msg.contains(&format!("fpath=({expected_quoted} $fpath)")));

        // Overwriting an existing file replaces it cleanly with no leftover temp files.
        fs::write(&bash_path, "stale").unwrap();
        install_completion(Shell::Bash, None, &install_env).unwrap();
        assert_eq!(
            fs::read_to_string(&bash_path).unwrap(),
            Shell::Bash.script()
        );
        let entries: Vec<_> = fs::read_dir(bash_path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("zrex")]);

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn top_level_completion_includes_forward_and_fwd() {
        let candidates = complete_candidates("", &[], None).await;
        assert!(candidates.contains(&"forward".to_owned()));
        assert!(candidates.contains(&"fwd".to_owned()));

        let filtered = complete_candidates("f", &[], None).await;
        assert_eq!(filtered, vec!["forward", "fwd"]);
    }

    #[tokio::test]
    async fn forward_subcommand_completion_suggests_all_six_subcommands() {
        let expected = vec!["new", "open", "share", "ssh-agent", "ls", "close"];
        assert_eq!(
            complete_candidates("", &args(&["forward"]), None).await,
            expected
        );
        assert_eq!(
            complete_candidates("", &args(&["fwd"]), None).await,
            expected
        );
        assert_eq!(
            complete_candidates("s", &args(&["forward"]), None).await,
            vec!["share", "ssh-agent"]
        );
    }

    #[tokio::test]
    async fn forward_close_completion_queries_live_forward_ids_from_mock_server() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        use crate::rex::test_support::{accept_ws, bind_tcp, handshake_control};

        let (listener, _addr) = bind_tcp().await;
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut ws = accept_ws(stream).await;
                    if handshake_control(&mut ws, None).await.is_none() {
                        return;
                    }
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(text) = msg else { continue };
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let method = req["method"].as_str().unwrap_or("");
                        let payload = match method {
                            "session.attach_all" | "session.list" => json!({
                                "sessions": [
                                    {"session_id": "session:s1", "label": "work"},
                                    {"session_id": "session:s2", "label": "play"},
                                ]
                            }),
                            "session.list_blocks" => {
                                let sid = req["payload"]["session_id"].as_str().unwrap_or("");
                                if sid == "session:s1" {
                                    json!({
                                        "blocks": [{
                                            "block_id": "block:0123456789abcdef",
                                            "creator_name": "com.superlogical.tunnel",
                                            "owner": "client:c1",
                                        }]
                                    })
                                } else {
                                    json!({
                                        "blocks": [{
                                            "block_id": "block:9999999999fedcba",
                                            "creator_name": "com.superlogical.tunnel",
                                            "owner": "client:c2",
                                        }]
                                    })
                                }
                            }
                            "session.list_clients" => json!({
                                "clients": [
                                    {"client_id": "client:c1", "label": "laptop", "connection_state": "connected"},
                                    {"client_id": "client:c2", "label": "desktop", "connection_state": "connected"},
                                ]
                            }),
                            "com.superlogical.tunnel.info" => {
                                let bid = req["payload"]["block_id"].as_str().unwrap_or("");
                                if bid.ends_with("abcdef") {
                                    json!({
                                        "flavor": "dial",
                                        "client_address": "127.0.0.1:8080",
                                        "target": "localhost:3000",
                                        "connections": 1,
                                        "ssh_agent": false,
                                    })
                                } else {
                                    json!({
                                        "flavor": "listen",
                                        "address": "127.0.0.1:9000",
                                        "client_target": "localhost:4000",
                                        "connections": 0,
                                        "ssh_agent": false,
                                    })
                                }
                            }
                            _ => json!({}),
                        };
                        let _ = ws
                            .send(Message::text(
                                json!({
                                    "type": "response",
                                    "id": req["id"],
                                    "seq": 1,
                                    "payload": payload,
                                })
                                .to_string(),
                            ))
                            .await;
                    }
                });
            }
        });

        let all = complete_candidates("", &args(&["-S", &url, "forward", "close"]), None).await;
        assert_eq!(
            all,
            vec![
                "abcdef\tclient -> server 127.0.0.1:8080 -> localhost:3000",
                "fedcba\tserver -> client 127.0.0.1:9000 -> localhost:4000",
            ]
        );

        let scoped = complete_candidates(
            "abc",
            &args(&["forward", "close", "-S", &url, "-s", "work"]),
            None,
        )
        .await;
        assert_eq!(
            scoped,
            vec!["abcdef\tclient -> server 127.0.0.1:8080 -> localhost:3000"]
        );

        server_task.abort();
    }

    #[test]
    fn embedded_completion_scripts_include_forward_subcommands_and_flags() {
        let required_tokens = [
            "forward",
            "fwd",
            "new",
            "open",
            "share",
            "ssh-agent",
            "ls",
            "close",
            "-s",
            "--session",
            "-L",
            "--local",
            "-R",
            "--remote",
            "-b",
            "--bind",
            "-p",
            "--port",
            "--url-only",
            "--agent",
            "-A",
            "--all",
            "--json",
            "-q",
            "--quiet",
            "--short",
            "--orphaned",
            "-v",
            "--verbose",
        ];
        for name in Shell::NAMES {
            let shell = Shell::parse(name).unwrap_or_else(|| panic!("unknown shell {name}"));
            let script = shell.script();
            for token in required_tokens {
                assert!(
                    script.contains(token),
                    "{name} completion script missing `{token}`"
                );
            }
        }
    }
}
