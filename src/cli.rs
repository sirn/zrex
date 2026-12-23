use std::path::PathBuf;

use anyhow::{Result, bail};

use crate::completion::{CompletionMode, Shell};
use crate::config::ServerConfig;
use crate::forward::spec::Direction;

pub(crate) const USAGE: &str = "\
zrex: use a session on a Rex server from a terminal

Usage:
  zrex [--server SERVER] ls
  zrex [--server SERVER] [--detach-key KEY] p|pick
  zrex [--server SERVER] [--detach-key KEY] a|attach [SESSION] [--window SELECTOR] [--block SELECTOR]
  zrex [--server SERVER] forward|fwd <new|open|share|ssh-agent|ls|close> [OPTIONS]
  zrex [--server SERVER] kill SESSION
  zrex completion zsh|bash|fish [--install [--dir DIR]]
  zrex --help | --version

Commands:
  ls                   List sessions, windows, splits (1.1, 1.2, ...), active (*)
                       markers, and live terminal titles or foreground processes.
                       Without --server or REX_SERVER, queries a running local
                       server and saved servers from config.toml (skipping an
                       absent local server when saved servers exist).
  p, pick              Fuzzy-search sessions, windows, and splits across a
                       running local server (or REX_SERVER) and saved servers.
                       With --server, searches only that server.
  a, attach [SESSION]  Attach to a session block. Creates a new session if no
                       match exists, or uses the first session when SESSION is
                       omitted. Without --window, attaches to the session's
                       active window without changing what Rex.app shows.
  forward, fwd         Manage TCP, Unix socket, and SSH agent port forwards:
                         new [-s SESSION] [-v] (-L SPEC | -R SPEC)...
                         open [-s SESSION] [-b ADDR] [-p PORT] [--url-only] TARGET
                         share [-s SESSION] [-b ADDR] [-p PORT] TARGET
                         ssh-agent [-s SESSION] [--agent PATH]
                         ls [-s SESSION] [-A|--all] [--json] [-q|--quiet] [--short[=BOOL]]
                         close [-s SESSION] [--orphaned] [--all] [FORWARD...]
  kill SESSION         Destroy the matching session on the target server.
  completion SHELL     Print a completion script for zsh, bash, or fish that
                       completes servers, sessions, windows, and blocks.

Arguments:
  SESSION              Matches a session label, full ID, or the last 4+
                       characters of an ID.

Options:
  -S, --server SERVER     Target server: saved alias from config.toml, `local`
                          (reserved), HTTP(S)/WS(S) URL, bare host:port,
                          unix:// socket URL (for example
                          unix:///path/to/server.sock), or ssh:// URL
                          (ssh://[USER@]HOST[:PORT][/SOCKET]). Overrides
                          REX_SERVER. Default: local Unix socket if running,
                          otherwise http://127.0.0.1:7297.
  -w, --window SELECTOR   Window for attach: 1-based number, label, window.block
                          (such as 1.2), or `-` for a new window with a server
                          label. An unmatched label creates a new window with
                          one shell block.
  -b, --block SELECTOR    Block inside the window for attach: 1-based number,
                          label, full ID, or 4+ character ID suffix.
  -d, --detach-key KEY    Detach key for attach and pick (default: ctrl-\\).
                          Accepts ctrl-a..ctrl-z, ctrl-\\, ctrl-], ctrl-^,
                          ctrl-_, ctrl-@, or none (off, disabled). Overrides
                          ZREX_DETACH_KEY and config.toml.
      --install           Write the completion script to the shell's user
                          completion directory (bash, fish, or zsh).
      --dir DIR           Target directory for `completion --install`.
  -h, --help              Print this help text and exit.
  -V, --version           Print version and exit.

Picker Controls (zrex pick):
  Type to filter by server, session, window/block, process, terminal title,
  or OSC 7501 program status.

  Up/Down, Tab/Shift-Tab  Move selection
  Left/Right              Switch tabs (windows, agents)
  Enter                   Attach to the selected target
  Ctrl-G                  Switch tabs (agents sorts by attention priority)
  Ctrl-F                  Open Forwards view for the selected server/session
  Ctrl-V                  Toggle compact / tree layout
  Ctrl-N                  Create a new session
  Ctrl-T                  Create a new window in a session
  Ctrl-R                  Rename session, window, or block (Ctrl-U resets)
  Ctrl-K                  Kill session, window, or block (s/w/b picks scope)
  Ctrl-U                  Clear the current input
  Ctrl-A / Ctrl-E         Move cursor to start or end of input (or Home/End)
  Alt-Left / Alt-Right    Move by word (also Ctrl-Left/Right, Alt-B/F)
  Esc                     Leave prompt, agents view, forwards dialog, or quit
  Ctrl-C, Ctrl-\\          Quit immediately (uses configured detach key)

While Attached:
  Ctrl-\\                  Detach and leave the session running. Returns to the
                          picker if launched from it (press twice to exit to
                          your shell).
  Alt-Ctrl-\\              Send a literal Ctrl-\\ to the remote block for nested
                          zrex (uses Alt with your configured detach key).

  Terminal output streams directly to your terminal, so native scrollback,
  mouse selection, clipboard, and OSC sequences work normally. zrex reconnects
  automatically when the connection drops.

Configuration & Environment:
  ~/.config/zrex/config.toml (or $XDG_CONFIG_HOME/zrex/config.toml)
    detach_key = \"ctrl-]\"   Default detach key
    picker_layout = \"tree\"  Default picker layout (compact or tree)
    [servers]               Saved server aliases (name = \"https://...\").
                            The name `local` is reserved.

  REX_SERVER                Default server (overridden by --server)
  REX_SESSION               Default session for forward commands (overridden by -s)
  ZREX_DETACH_KEY           Default detach key (overridden by --detach-key)
  ZREX_PICKER_LAYOUT        Default picker layout (compact or tree)
  XDG_CONFIG_HOME           Overrides ~/.config for config.toml and fish
  XDG_DATA_HOME             Overrides ~/.local/share for bash and zsh

Examples:
  zrex pick                      Open the interactive fuzzy picker
  zrex ls                        List sessions on local and saved servers
  zrex -S office a work          Attach to or create session `work` on `office`
  zrex a work -w 1.2             Attach to window 1, split block 2
  zrex a work -w -               Create a new window in `work` and attach
  zrex -d ctrl-] a work          Attach using Ctrl-] as the detach key
  zrex fwd new -L 8080:localhost:3000  Forward local port 8080 to remote 3000
  zrex fwd open 3000             Forward remote port 3000 and open in browser
  zrex fwd ls                    List active forwards across servers
  zrex completion zsh --install  Install zsh tab completions";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ForwardCommand {
    New {
        session: Option<String>,
        specs: Vec<(Direction, String)>,
        verbose: bool,
    },
    Open {
        session: Option<String>,
        bind: Option<String>,
        port: Option<u16>,
        url_only: bool,
        target: String,
    },
    Share {
        session: Option<String>,
        bind: Option<String>,
        port: Option<u16>,
        target: String,
    },
    SshAgent {
        session: Option<String>,
        agent: Option<PathBuf>,
    },
    List {
        session: Option<String>,
        all: bool,
        json: bool,
        quiet: bool,
        short: bool,
    },
    Close {
        session: Option<String>,
        orphaned: bool,
        all: bool,
        ids: Vec<String>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Help,
    Version,
    List,
    Pick {
        detach_key: Option<String>,
    },
    Attach {
        target: Option<String>,
        window: Option<String>,
        block: Option<String>,
        detach_key: Option<String>,
    },
    Forward(ForwardCommand),
    Kill {
        target: String,
    },
    Completion {
        shell: Shell,
        mode: CompletionMode,
    },
    Unknown(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Subcommand {
    List,
    Pick,
    Attach,
    Forward,
    Kill,
    Completion,
}

impl Subcommand {
    pub(crate) const COMPLETION_NAMES: [&str; 9] = [
        "a",
        "attach",
        "forward",
        "fwd",
        "kill",
        "ls",
        "p",
        "pick",
        "completion",
    ];

    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "ls" => Some(Self::List),
            "p" | "pick" => Some(Self::Pick),
            "a" | "attach" => Some(Self::Attach),
            "forward" | "fwd" => Some(Self::Forward),
            "kill" => Some(Self::Kill),
            "completion" => Some(Self::Completion),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ValueOption {
    Server,
    Window,
    Block,
    DetachKey,
    Dir,
}

#[derive(Default)]
pub(crate) struct Arguments {
    pub(crate) server: Option<String>,
    pub(crate) command: Option<String>,
    pub(crate) target: Option<String>,
    pub(crate) window: Option<String>,
    block: Option<String>,
    detach_key: Option<String>,
    install: bool,
    dir: Option<String>,
    forward_args: Vec<String>,
    pub(crate) pending: Option<ValueOption>,
    pub(crate) early_command: Option<Command>,
}

impl Arguments {
    /// A value flag at the end is an error for execution, but completion
    /// uses it to decide what kind of value to suggest.
    pub(crate) fn scan(args: impl IntoIterator<Item = String>) -> Result<Self> {
        let mut parsed = Self::default();
        let mut in_forward = false;
        for arg in args {
            if in_forward {
                parsed.forward_args.push(arg);
                continue;
            }
            if let Some(option) = parsed.pending.take() {
                let slot = match option {
                    ValueOption::Server => &mut parsed.server,
                    ValueOption::Window => &mut parsed.window,
                    ValueOption::Block => &mut parsed.block,
                    ValueOption::DetachKey => &mut parsed.detach_key,
                    ValueOption::Dir => &mut parsed.dir,
                };
                *slot = Some(arg);
                continue;
            }
            match arg.as_str() {
                "-h" | "--help" => parsed.early_command = Some(Command::Help),
                "-V" | "--version" => parsed.early_command = Some(Command::Version),
                "-S" | "--server" => parsed.pending = Some(ValueOption::Server),
                "-w" | "--window" => parsed.pending = Some(ValueOption::Window),
                "-b" | "--block" => parsed.pending = Some(ValueOption::Block),
                "-d" | "--detach-key" => parsed.pending = Some(ValueOption::DetachKey),
                "--install" => parsed.install = true,
                "--dir" => parsed.pending = Some(ValueOption::Dir),
                _ if parsed.command.is_none() => {
                    if Subcommand::parse(&arg) == Some(Subcommand::Forward) {
                        in_forward = true;
                    }
                    parsed.command = Some(arg);
                }
                _ if parsed.target.is_none() => parsed.target = Some(arg),
                _ => anyhow::bail!("unexpected argument {arg}"),
            }
            if parsed.early_command.is_some() {
                break;
            }
        }
        Ok(parsed)
    }
}

pub(crate) fn parse_args(
    args: impl IntoIterator<Item = String>,
    env_server: Option<String>,
) -> Result<(ServerConfig, Command)> {
    let Arguments {
        server,
        command,
        target,
        window,
        block,
        detach_key,
        install,
        dir,
        forward_args,
        pending,
        early_command,
    } = Arguments::scan(args)?;
    if let Some(command) = early_command {
        return Ok((ServerConfig::from_sources(server, env_server), command));
    }
    match pending {
        Some(ValueOption::Server) => anyhow::bail!("--server needs a server name or address"),
        Some(ValueOption::Window) => anyhow::bail!("--window needs a window number, a label, or -"),
        Some(ValueOption::Block) => {
            anyhow::bail!("--block needs a block number, a label, or an ID")
        }
        Some(ValueOption::DetachKey) => {
            anyhow::bail!("--detach-key needs a key such as ctrl-\\, ctrl-], or none")
        }
        Some(ValueOption::Dir) => anyhow::bail!("--dir needs a directory path"),
        None => {}
    }
    if command.as_deref().and_then(Subcommand::parse) == Some(Subcommand::Forward) {
        if window.is_some() || block.is_some() || detach_key.is_some() || install || dir.is_some() {
            bail!(
                "usage: zrex [--server SERVER] forward|fwd <new|open|share|ssh-agent|ls|close> [OPTIONS]"
            );
        }
        let (server, cmd) = parse_forward_args(server, forward_args)?;
        return Ok((ServerConfig::from_sources(server, env_server), cmd));
    }
    let server = ServerConfig::from_sources(server, env_server);
    let cmd = match command.as_deref() {
        Some(name) => match Subcommand::parse(name) {
            Some(Subcommand::List) => {
                if target.is_some()
                    || window.is_some()
                    || block.is_some()
                    || detach_key.is_some()
                    || install
                    || dir.is_some()
                {
                    anyhow::bail!("usage: zrex [--server SERVER] ls");
                }
                Command::List
            }
            Some(Subcommand::Pick) => {
                if target.is_some()
                    || window.is_some()
                    || block.is_some()
                    || install
                    || dir.is_some()
                {
                    anyhow::bail!("usage: zrex [--server SERVER] [--detach-key KEY] p|pick");
                }
                Command::Pick { detach_key }
            }
            Some(Subcommand::Attach) => {
                if install || dir.is_some() {
                    anyhow::bail!(
                        "usage: zrex [--server SERVER] [--detach-key KEY] a|attach [SESSION] [--window SELECTOR] [--block SELECTOR]"
                    );
                }
                Command::Attach {
                    target,
                    window,
                    block,
                    detach_key,
                }
            }
            Some(Subcommand::Forward) => unreachable!("handled before server resolution"),
            Some(Subcommand::Kill) => {
                if window.is_some()
                    || block.is_some()
                    || detach_key.is_some()
                    || install
                    || dir.is_some()
                {
                    anyhow::bail!("usage: zrex [--server SERVER] kill SESSION");
                }
                match target {
                    Some(target) => Command::Kill { target },
                    None => anyhow::bail!("kill needs a session"),
                }
            }
            Some(Subcommand::Completion) => {
                if window.is_some()
                    || block.is_some()
                    || detach_key.is_some()
                    || (dir.is_some() && !install)
                {
                    anyhow::bail!("usage: zrex completion zsh|bash|fish [--install [--dir DIR]]");
                }
                if dir.as_deref() == Some("") {
                    anyhow::bail!("--dir needs a directory path");
                }
                let shell = match target.as_deref() {
                    Some(other) => match Shell::parse(other) {
                        Some(shell) => shell,
                        None => {
                            anyhow::bail!(
                                "no completion script for {other}; use zsh, bash, or fish"
                            )
                        }
                    },
                    None => anyhow::bail!("completion needs zsh, bash, or fish"),
                };
                let mode = if install {
                    CompletionMode::Install {
                        dir: dir.map(PathBuf::from),
                    }
                } else {
                    CompletionMode::Print
                };
                Command::Completion { shell, mode }
            }
            None => Command::Unknown(name.to_owned()),
        },
        None => Command::Help,
    };
    Ok((server, cmd))
}

fn parse_forward_args(
    mut server: Option<String>,
    args: Vec<String>,
) -> Result<(Option<String>, Command)> {
    let mut iter = args.into_iter();
    let mut subcmd = None;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok((server, Command::Help)),
            "-V" | "--version" => return Ok((server, Command::Version)),
            "-S" | "--server" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--server needs a server name or address"))?;
                server = Some(value);
            }
            _ if arg.starts_with('-') => {
                bail!("unexpected option {arg} before forward subcommand");
            }
            _ => {
                subcmd = Some(arg);
                break;
            }
        }
    }
    let Some(subcmd) = subcmd else {
        bail!("forward needs a subcommand: new, open, share, ssh-agent, ls, or close");
    };

    match subcmd.as_str() {
        "new" => parse_forward_new(server, iter),
        "open" => parse_forward_open(server, iter),
        "share" => parse_forward_share(server, iter),
        "ssh-agent" => parse_forward_ssh_agent(server, iter),
        "ls" => parse_forward_ls(server, iter),
        "close" => parse_forward_close(server, iter),
        other => bail!(
            "unknown forward subcommand {other}; use new, open, share, ssh-agent, ls, or close"
        ),
    }
}

fn parse_forward_new(
    mut server: Option<String>,
    mut iter: impl Iterator<Item = String>,
) -> Result<(Option<String>, Command)> {
    let mut session = None;
    let mut specs = Vec::new();
    let mut verbose = false;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok((server, Command::Help)),
            "-V" | "--version" => return Ok((server, Command::Version)),
            "-S" | "--server" => {
                server =
                    Some(iter.next().ok_or_else(|| {
                        anyhow::anyhow!("--server needs a server name or address")
                    })?);
            }
            "-s" | "--session" => {
                session = Some(
                    iter.next()
                        .ok_or_else(|| anyhow::anyhow!("--session needs a session selector"))?,
                );
            }
            "-L" | "--local" => {
                let spec = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("-L/--local needs a forward spec"))?;
                specs.push((Direction::Local, spec));
            }
            "-R" | "--remote" => {
                let spec = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("-R/--remote needs a forward spec"))?;
                specs.push((Direction::Remote, spec));
            }
            "-v" | "--verbose" => verbose = true,
            _ => bail!("unexpected argument {arg}"),
        }
    }

    if specs.is_empty() {
        bail!("forward new requires at least one -L or -R spec");
    }

    Ok((
        server,
        Command::Forward(ForwardCommand::New {
            session,
            specs,
            verbose,
        }),
    ))
}

fn parse_forward_open(
    mut server: Option<String>,
    mut iter: impl Iterator<Item = String>,
) -> Result<(Option<String>, Command)> {
    let mut session = None;
    let mut bind = None;
    let mut port = None;
    let mut url_only = false;
    let mut target = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok((server, Command::Help)),
            "-V" | "--version" => return Ok((server, Command::Version)),
            "-S" | "--server" => {
                server =
                    Some(iter.next().ok_or_else(|| {
                        anyhow::anyhow!("--server needs a server name or address")
                    })?);
            }
            "-s" | "--session" => {
                session = Some(
                    iter.next()
                        .ok_or_else(|| anyhow::anyhow!("--session needs a session selector"))?,
                );
            }
            "-b" | "--bind" => {
                bind = Some(
                    iter.next()
                        .ok_or_else(|| anyhow::anyhow!("--bind needs an address"))?,
                );
            }
            "-p" | "--port" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--port needs a TCP port number"))?;
                let parsed: u16 = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid --port value `{raw}`"))?;
                port = Some(parsed);
            }
            "--url-only" => url_only = true,
            _ if arg.starts_with('-') => bail!("unexpected option {arg}"),
            _ if target.is_none() => target = Some(arg),
            _ => bail!("unexpected argument {arg}"),
        }
    }

    let Some(target) = target else {
        bail!("forward open needs a target (URL, host:port, port, or block)");
    };

    Ok((
        server,
        Command::Forward(ForwardCommand::Open {
            session,
            bind,
            port,
            url_only,
            target,
        }),
    ))
}

fn parse_forward_share(
    mut server: Option<String>,
    mut iter: impl Iterator<Item = String>,
) -> Result<(Option<String>, Command)> {
    let mut session = None;
    let mut bind = None;
    let mut port = None;
    let mut target = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok((server, Command::Help)),
            "-V" | "--version" => return Ok((server, Command::Version)),
            "-S" | "--server" => {
                server =
                    Some(iter.next().ok_or_else(|| {
                        anyhow::anyhow!("--server needs a server name or address")
                    })?);
            }
            "-s" | "--session" => {
                session = Some(
                    iter.next()
                        .ok_or_else(|| anyhow::anyhow!("--session needs a session selector"))?,
                );
            }
            "-b" | "--bind" => {
                bind = Some(
                    iter.next()
                        .ok_or_else(|| anyhow::anyhow!("--bind needs an address"))?,
                );
            }
            "-p" | "--port" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--port needs a TCP port number"))?;
                let parsed: u16 = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid --port value `{raw}`"))?;
                port = Some(parsed);
            }
            _ if arg.starts_with('-') => bail!("unexpected option {arg}"),
            _ if target.is_none() => target = Some(arg),
            _ => bail!("unexpected argument {arg}"),
        }
    }

    let Some(target) = target else {
        bail!("forward share needs a target (URL, host:port, or port)");
    };

    Ok((
        server,
        Command::Forward(ForwardCommand::Share {
            session,
            bind,
            port,
            target,
        }),
    ))
}

fn parse_forward_ssh_agent(
    mut server: Option<String>,
    mut iter: impl Iterator<Item = String>,
) -> Result<(Option<String>, Command)> {
    let mut session = None;
    let mut agent = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok((server, Command::Help)),
            "-V" | "--version" => return Ok((server, Command::Version)),
            "-S" | "--server" => {
                server =
                    Some(iter.next().ok_or_else(|| {
                        anyhow::anyhow!("--server needs a server name or address")
                    })?);
            }
            "-s" | "--session" => {
                session = Some(
                    iter.next()
                        .ok_or_else(|| anyhow::anyhow!("--session needs a session selector"))?,
                );
            }
            "--agent" => {
                let path = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--agent needs a socket path"))?;
                agent = Some(PathBuf::from(path));
            }
            _ => bail!("unexpected argument {arg}"),
        }
    }

    Ok((
        server,
        Command::Forward(ForwardCommand::SshAgent { session, agent }),
    ))
}

fn parse_forward_ls(
    mut server: Option<String>,
    mut iter: impl Iterator<Item = String>,
) -> Result<(Option<String>, Command)> {
    let mut session = None;
    let mut all = false;
    let mut json = false;
    let mut quiet = false;
    let mut short = true;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok((server, Command::Help)),
            "-V" | "--version" => return Ok((server, Command::Version)),
            "-S" | "--server" => {
                server =
                    Some(iter.next().ok_or_else(|| {
                        anyhow::anyhow!("--server needs a server name or address")
                    })?);
            }
            "-s" | "--session" => {
                session = Some(
                    iter.next()
                        .ok_or_else(|| anyhow::anyhow!("--session needs a session selector"))?,
                );
            }
            "-A" | "--all" => all = true,
            "--json" => json = true,
            "-q" | "--quiet" => quiet = true,
            "--short" | "--short=true" => short = true,
            "--short=false" => short = false,
            _ if arg.starts_with("--short=") => {
                bail!("invalid --short value in `{arg}`; use true or false");
            }
            _ => bail!("unexpected argument {arg}"),
        }
    }

    Ok((
        server,
        Command::Forward(ForwardCommand::List {
            session,
            all,
            json,
            quiet,
            short,
        }),
    ))
}

fn parse_forward_close(
    mut server: Option<String>,
    mut iter: impl Iterator<Item = String>,
) -> Result<(Option<String>, Command)> {
    let mut session = None;
    let mut orphaned = false;
    let mut all = false;
    let mut ids = Vec::new();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok((server, Command::Help)),
            "-V" | "--version" => return Ok((server, Command::Version)),
            "-S" | "--server" => {
                server =
                    Some(iter.next().ok_or_else(|| {
                        anyhow::anyhow!("--server needs a server name or address")
                    })?);
            }
            "-s" | "--session" => {
                session = Some(
                    iter.next()
                        .ok_or_else(|| anyhow::anyhow!("--session needs a session selector"))?,
                );
            }
            "--orphaned" => orphaned = true,
            "--all" => all = true,
            _ if arg.starts_with('-') => bail!("unexpected option {arg}"),
            _ => ids.push(arg),
        }
    }

    if !all && !orphaned && ids.is_empty() {
        bail!("forward close requires at least one forward ID, --all, or --orphaned");
    }
    if all && orphaned {
        bail!("cannot combine --all and --orphaned");
    }
    if (all || orphaned) && !ids.is_empty() {
        bail!("cannot combine --all or --orphaned with explicit forward IDs");
    }

    Ok((
        server,
        Command::Forward(ForwardCommand::Close {
            session,
            orphaned,
            all,
            ids,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn pick_distinguishes_a_server_override_from_the_environment_default() {
        let env = Some("https://default.example".to_owned());
        for subcommand in ["pick", "p"] {
            assert_eq!(
                parse_args(args(&[subcommand]), env.clone()).unwrap(),
                (
                    ServerConfig::Env("https://default.example".to_owned()),
                    Command::Pick { detach_key: None }
                )
            );
            assert_eq!(
                parse_args(
                    args(&[subcommand, "-S", "https://only.example", "-d", "ctrl-]"]),
                    env.clone()
                )
                .unwrap(),
                (
                    ServerConfig::Explicit("https://only.example".to_owned()),
                    Command::Pick {
                        detach_key: Some("ctrl-]".to_owned())
                    }
                )
            );
            assert!(parse_args(args(&[subcommand, "--window", "1"]), None).is_err());
            assert!(parse_args(args(&[subcommand, "extra"]), None).is_err());
        }
    }

    #[test]
    fn bare_command_shows_help() {
        assert_eq!(
            parse_args(args(&[]), None).unwrap(),
            (ServerConfig::Default, Command::Help)
        );
        assert_eq!(
            parse_args(args(&["-S", "office"]), None).unwrap(),
            (ServerConfig::Explicit("office".to_owned()), Command::Help)
        );

        assert_eq!(parse_args(args(&["-h"]), None).unwrap().1, Command::Help);
        assert_eq!(
            parse_args(args(&["--help"]), None).unwrap().1,
            Command::Help
        );
        assert_eq!(
            parse_args(args(&["--version"]), None).unwrap().1,
            Command::Version
        );
        assert_eq!(
            parse_args(args(&["bogus"]), None).unwrap().1,
            Command::Unknown("bogus".to_owned())
        );
    }

    #[test]
    fn parses_cli_flags_and_commands() {
        let (server, cmd) = parse_args(args(&["ls"]), None).unwrap();
        assert_eq!(server, ServerConfig::Default);
        assert_eq!(cmd, Command::List);
        assert_eq!(
            parse_args(args(&["ls"]), Some(String::new())).unwrap().0,
            ServerConfig::Default
        );

        let (server, cmd) = parse_args(
            args(&["-S", "https://example.com", "a", "work", "-w", "1.2"]),
            Some("http://env:7297".to_owned()),
        )
        .unwrap();
        assert_eq!(
            server,
            ServerConfig::Explicit("https://example.com".to_owned())
        );
        assert_eq!(
            cmd,
            Command::Attach {
                target: Some("work".to_owned()),
                window: Some("1.2".to_owned()),
                block: None,
                detach_key: None,
            }
        );

        let (_, cmd) = parse_args(
            args(&[
                "attach",
                "work",
                "--window",
                "1",
                "--block",
                "2",
                "--detach-key",
                "none",
            ]),
            None,
        )
        .unwrap();
        assert_eq!(
            cmd,
            Command::Attach {
                target: Some("work".to_owned()),
                window: Some("1".to_owned()),
                block: Some("2".to_owned()),
                detach_key: Some("none".to_owned()),
            }
        );

        let (server, cmd) =
            parse_args(args(&["kill", "work"]), Some("http://env:7297".to_owned())).unwrap();
        assert_eq!(server, ServerConfig::Env("http://env:7297".to_owned()));
        assert_eq!(
            cmd,
            Command::Kill {
                target: "work".to_owned()
            }
        );

        assert!(parse_args(args(&["kill"]), None).is_err());
        assert!(parse_args(args(&["kill", "work", "--detach-key", "ctrl-]"]), None).is_err());
        assert!(parse_args(args(&["ls", "-d", "ctrl-]"]), None).is_err());
        assert!(parse_args(args(&["-S"]), None).is_err());
        assert!(parse_args(args(&["-d"]), None).is_err());
        assert!(parse_args(args(&["-w"]), None).is_err());
        assert!(parse_args(args(&["-b"]), None).is_err());
        assert!(parse_args(args(&["a", "one", "two"]), None).is_err());

        assert_eq!(
            parse_args(args(&["completion", "zsh"]), None).unwrap().1,
            Command::Completion {
                shell: Shell::Zsh,
                mode: CompletionMode::Print,
            }
        );
        assert_eq!(
            parse_args(args(&["completion", "bash", "--install"]), None)
                .unwrap()
                .1,
            Command::Completion {
                shell: Shell::Bash,
                mode: CompletionMode::Install { dir: None },
            }
        );
        assert_eq!(
            parse_args(args(&["completion", "--install", "zsh"]), None)
                .unwrap()
                .1,
            Command::Completion {
                shell: Shell::Zsh,
                mode: CompletionMode::Install { dir: None },
            }
        );
        assert_eq!(
            parse_args(
                args(&["completion", "zsh", "--install", "--dir", "/tmp/zfunc"]),
                None
            )
            .unwrap()
            .1,
            Command::Completion {
                shell: Shell::Zsh,
                mode: CompletionMode::Install {
                    dir: Some(PathBuf::from("/tmp/zfunc")),
                },
            }
        );
        assert_eq!(
            parse_args(
                args(&["completion", "--install", "--dir", "/tmp/fish", "fish"]),
                None
            )
            .unwrap()
            .1,
            Command::Completion {
                shell: Shell::Fish,
                mode: CompletionMode::Install {
                    dir: Some(PathBuf::from("/tmp/fish")),
                },
            }
        );
        assert!(parse_args(args(&["completion", "powershell"]), None).is_err());
        assert!(parse_args(args(&["completion"]), None).is_err());
        assert!(parse_args(args(&["completion", "--install"]), None).is_err());
        assert!(parse_args(args(&["completion", "zsh", "--dir", "/tmp/zfunc"]), None).is_err());
        assert!(parse_args(args(&["completion", "zsh", "--install", "--dir"]), None).is_err());
        assert!(parse_args(args(&["completion", "zsh", "--install", "--dir", ""]), None).is_err());
    }

    #[test]
    fn parse_args_rejects_unused_flags_and_positional_targets() {
        for bad_ls in [
            args(&["ls", "work"]),
            args(&["ls", "--window", "1"]),
            args(&["ls", "-w", "1"]),
            args(&["ls", "--block", "1"]),
            args(&["ls", "-b", "1"]),
            args(&["ls", "--install"]),
            args(&["ls", "--dir", "/tmp"]),
        ] {
            let err = parse_args(bad_ls, None).unwrap_err();
            assert_eq!(err.to_string(), "usage: zrex [--server SERVER] ls");
        }

        for bad_pick in [args(&["pick", "--install"]), args(&["p", "--dir", "/tmp"])] {
            let err = parse_args(bad_pick, None).unwrap_err();
            assert_eq!(
                err.to_string(),
                "usage: zrex [--server SERVER] [--detach-key KEY] p|pick"
            );
        }

        for bad_attach in [
            args(&["a", "work", "--install"]),
            args(&["attach", "--dir", "/tmp"]),
        ] {
            let err = parse_args(bad_attach, None).unwrap_err();
            assert_eq!(
                err.to_string(),
                "usage: zrex [--server SERVER] [--detach-key KEY] a|attach [SESSION] [--window SELECTOR] [--block SELECTOR]"
            );
        }

        for bad_kill in [
            args(&["kill", "work", "--window", "1"]),
            args(&["kill", "work", "-w", "1"]),
            args(&["kill", "work", "--block", "1"]),
            args(&["kill", "work", "-b", "1"]),
            args(&["kill", "--window", "1"]),
            args(&["kill", "work", "--install"]),
            args(&["kill", "work", "--dir", "/tmp"]),
        ] {
            let err = parse_args(bad_kill, None).unwrap_err();
            assert_eq!(
                err.to_string(),
                "usage: zrex [--server SERVER] kill SESSION"
            );
        }

        for bad_completion in [
            args(&["completion", "zsh", "--window", "1"]),
            args(&["completion", "zsh", "-w", "1"]),
            args(&["completion", "bash", "--block", "1"]),
            args(&["completion", "fish", "-b", "1"]),
            args(&["completion", "--window", "1"]),
            args(&["completion", "zsh", "--dir", "/tmp/zfunc"]),
            args(&["completion", "--dir", "/tmp/zfunc"]),
        ] {
            let err = parse_args(bad_completion, None).unwrap_err();
            assert_eq!(
                err.to_string(),
                "usage: zrex completion zsh|bash|fish [--install [--dir DIR]]"
            );
        }
    }

    #[test]
    fn parses_forward_new_open_share_ssh_agent_ls_close() {
        for sub in ["forward", "fwd"] {
            let (server, cmd) = parse_args(
                args(&[
                    "-S",
                    "office",
                    sub,
                    "new",
                    "-s",
                    "work",
                    "-v",
                    "-L",
                    "8080:localhost:3000",
                    "--remote",
                    "9000:127.0.0.1:4000",
                    "--local",
                    "/tmp/a.sock:/var/run/b.sock",
                ]),
                None,
            )
            .unwrap();
            assert_eq!(server, ServerConfig::Explicit("office".to_owned()));
            assert_eq!(
                cmd,
                Command::Forward(ForwardCommand::New {
                    session: Some("work".to_owned()),
                    specs: vec![
                        (Direction::Local, "8080:localhost:3000".to_owned()),
                        (Direction::Remote, "9000:127.0.0.1:4000".to_owned()),
                        (Direction::Local, "/tmp/a.sock:/var/run/b.sock".to_owned()),
                    ],
                    verbose: true,
                })
            );

            let (server, cmd) = parse_args(
                args(&[
                    sub,
                    "-S",
                    "prod",
                    "open",
                    "--session",
                    "dev",
                    "-b",
                    "*",
                    "-p",
                    "8081",
                    "--url-only",
                    "http://localhost:3000/app",
                ]),
                None,
            )
            .unwrap();
            assert_eq!(server, ServerConfig::Explicit("prod".to_owned()));
            assert_eq!(
                cmd,
                Command::Forward(ForwardCommand::Open {
                    session: Some("dev".to_owned()),
                    bind: Some("*".to_owned()),
                    port: Some(8081),
                    url_only: true,
                    target: "http://localhost:3000/app".to_owned(),
                })
            );

            let (server, cmd) = parse_args(
                args(&[
                    sub, "share", "--bind", "0.0.0.0", "--port", "9090", "3000", "--server", "lab",
                ]),
                None,
            )
            .unwrap();
            assert_eq!(server, ServerConfig::Explicit("lab".to_owned()));
            assert_eq!(
                cmd,
                Command::Forward(ForwardCommand::Share {
                    session: None,
                    bind: Some("0.0.0.0".to_owned()),
                    port: Some(9090),
                    target: "3000".to_owned(),
                })
            );

            let (_, cmd) = parse_args(
                args(&[sub, "ssh-agent", "-s", "work", "--agent", "/tmp/agent.sock"]),
                None,
            )
            .unwrap();
            assert_eq!(
                cmd,
                Command::Forward(ForwardCommand::SshAgent {
                    session: Some("work".to_owned()),
                    agent: Some(PathBuf::from("/tmp/agent.sock")),
                })
            );

            let (_, cmd) = parse_args(args(&[sub, "ls"]), None).unwrap();
            assert_eq!(
                cmd,
                Command::Forward(ForwardCommand::List {
                    session: None,
                    all: false,
                    json: false,
                    quiet: false,
                    short: true,
                })
            );

            let (_, cmd) = parse_args(
                args(&[
                    sub,
                    "ls",
                    "-s",
                    "work",
                    "-A",
                    "--json",
                    "-q",
                    "--short=false",
                ]),
                None,
            )
            .unwrap();
            assert_eq!(
                cmd,
                Command::Forward(ForwardCommand::List {
                    session: Some("work".to_owned()),
                    all: true,
                    json: true,
                    quiet: true,
                    short: false,
                })
            );

            let (_, cmd) = parse_args(args(&[sub, "ls", "--short=true"]), None).unwrap();
            assert_eq!(
                cmd,
                Command::Forward(ForwardCommand::List {
                    session: None,
                    all: false,
                    json: false,
                    quiet: false,
                    short: true,
                })
            );

            let (_, cmd) = parse_args(
                args(&[sub, "close", "-s", "work", "abc123", "block:def456"]),
                None,
            )
            .unwrap();
            assert_eq!(
                cmd,
                Command::Forward(ForwardCommand::Close {
                    session: Some("work".to_owned()),
                    orphaned: false,
                    all: false,
                    ids: vec!["abc123".to_owned(), "block:def456".to_owned()],
                })
            );

            let (_, cmd) = parse_args(args(&[sub, "close", "--orphaned"]), None).unwrap();
            assert_eq!(
                cmd,
                Command::Forward(ForwardCommand::Close {
                    session: None,
                    orphaned: true,
                    all: false,
                    ids: Vec::new(),
                })
            );

            let (_, cmd) = parse_args(args(&[sub, "close", "--all"]), None).unwrap();
            assert_eq!(
                cmd,
                Command::Forward(ForwardCommand::Close {
                    session: None,
                    orphaned: false,
                    all: true,
                    ids: Vec::new(),
                })
            );
        }
    }

    #[test]
    fn rejects_invalid_forward_combinations() {
        for bad in [
            args(&["forward"]),
            args(&["fwd", "bogus"]),
            args(&["forward", "new"]),
            args(&["forward", "new", "-L"]),
            args(&["forward", "new", "-L", "8080:localhost:3000", "extra"]),
            args(&["forward", "open"]),
            args(&["forward", "open", "-p", "notaport", "3000"]),
            args(&["forward", "open", "3000", "extra"]),
            args(&["forward", "share"]),
            args(&["forward", "share", "--url-only", "3000"]),
            args(&["forward", "ssh-agent", "extra"]),
            args(&["forward", "ls", "--short=maybe"]),
            args(&["forward", "ls", "extra"]),
            args(&["forward", "close"]),
            args(&["forward", "close", "--all", "--orphaned"]),
            args(&["forward", "close", "--all", "abc123"]),
            args(&["forward", "close", "--orphaned", "abc123"]),
            args(&["-w", "1", "forward", "ls"]),
        ] {
            assert!(
                parse_args(bad.clone(), None).is_err(),
                "expected error for {bad:?}"
            );
        }
    }
}
