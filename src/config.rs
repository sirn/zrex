use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::rex::ServerAddress;
use crate::rex::control::{Control, Events};
use crate::text::clean_one_line;

pub const DISCOVERY_TIME: Duration = Duration::from_secs(3);

/// Key binding that detaches from an attached Rex block (and quits the picker).
/// Pressing `Alt` with the configured key forwards the literal control byte to
/// the remote block so nested `zrex` sessions can be detached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetachKey {
    /// ASCII control character (`0x00..=0x1f`, excluding `0x1b` / ESC).
    Ctrl(u8),
    /// Disables local detach interception so every key reaches the remote block.
    None,
}

impl Default for DetachKey {
    fn default() -> Self {
        Self::Ctrl(0x1c) // Ctrl-\
    }
}

impl DetachKey {
    pub const COMPLETION_CANDIDATES: [&'static str; 5] =
        ["ctrl-\\", "ctrl-]", "ctrl-^", "ctrl-_", "none"];

    pub fn ctrl_byte(self) -> Option<u8> {
        match self {
            Self::Ctrl(byte) => Some(byte),
            Self::None => None,
        }
    }
}

impl fmt::Display for DetachKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("none"),
            Self::Ctrl(byte) => match *byte {
                0x00 => f.write_str("Ctrl-@"),
                0x01..=0x1a => write!(f, "Ctrl-{}", (b'A' + byte - 1) as char),
                0x1c => f.write_str("Ctrl-\\"),
                0x1d => f.write_str("Ctrl-]"),
                0x1e => f.write_str("Ctrl-^"),
                0x1f => f.write_str("Ctrl-_"),
                other => write!(f, "0x{other:02x}"),
            },
        }
    }
}

impl FromStr for DetachKey {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "none" | "off" | "disabled") {
            return Ok(Self::None);
        }
        let key = lower
            .strip_prefix("ctrl-")
            .or_else(|| lower.strip_prefix("ctrl+"))
            .or_else(|| lower.strip_prefix("c-"))
            .or_else(|| lower.strip_prefix('^'))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid detach key `{trimmed}`; use e.g. ctrl-\\, ctrl-], ctrl-a..ctrl-z, or none"
                )
            })?;
        match key {
            "@" | "space" => Ok(Self::Ctrl(0x00)),
            "[" | "esc" | "escape" => {
                bail!("ctrl-[ conflicts with terminal escape sequences; choose another detach key")
            }
            "\\" | "backslash" => Ok(Self::Ctrl(0x1c)),
            "]" => Ok(Self::Ctrl(0x1d)),
            "^" | "6" => Ok(Self::Ctrl(0x1e)),
            "_" => Ok(Self::Ctrl(0x1f)),
            single if single.len() == 1 && single.as_bytes()[0].is_ascii_lowercase() => {
                Ok(Self::Ctrl(single.as_bytes()[0] - b'a' + 1))
            }
            _ => bail!(
                "invalid detach key `{trimmed}`; use e.g. ctrl-\\, ctrl-], ctrl-a..ctrl-z, or none"
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PickerLayout {
    #[default]
    Compact,
    Tree,
}

impl PickerLayout {
    pub fn toggle(self) -> Self {
        match self {
            Self::Compact => Self::Tree,
            Self::Tree => Self::Compact,
        }
    }
}

impl FromStr for PickerLayout {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "compact" => Ok(Self::Compact),
            "tree" => Ok(Self::Tree),
            _ => bail!("invalid picker layout `{trimmed}`; use `compact` or `tree`"),
        }
    }
}

#[derive(Clone, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub detach_key: Option<String>,
    #[serde(default)]
    pub picker_layout: Option<String>,
    #[serde(default)]
    pub allow_remote_open: Option<bool>,
    #[serde(default)]
    pub servers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub name: String,
    pub address: ServerAddress,
}

pub struct SavedServers {
    pub servers: Vec<Server>,
    pub configured: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedServer {
    pub server: Server,
    pub named: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerConfig {
    Explicit(String),
    Env(String),
    Default,
}

impl ServerConfig {
    pub fn from_sources(flag: Option<String>, env: Option<String>) -> Self {
        if let Some(address) = flag {
            Self::Explicit(address)
        } else if let Some(address) = env.filter(|address| !address.is_empty()) {
            Self::Env(address)
        } else {
            Self::Default
        }
    }

    pub async fn connect(&self) -> Result<(ServerAddress, Control, Events)> {
        match self {
            Self::Explicit(target) | Self::Env(target) => {
                if !target.is_empty() && !target.contains("://") {
                    if is_builtin_local(target) {
                        return Control::connect_local_if_running(&[])
                            .await
                            .ok_or_else(|| anyhow::anyhow!("local: server is not running"));
                    }
                    let server = resolve_server_in(&load_config()?, target)
                        .await?
                        .server
                        .address;
                    let (ctrl, events) = Control::connect(&server, None).await?;
                    return Ok((server, ctrl, events));
                }
                let server = resolve_server(target).await?.server.address;
                let (ctrl, events) = Control::connect(&server, None).await?;
                Ok((server, ctrl, events))
            }
            Self::Default => {
                let server = ServerAddress::local_or_loopback().await;
                let (ctrl, events) = Control::connect(&server, None).await?;
                Ok((server, ctrl, events))
            }
        }
    }
}

pub fn is_builtin_local(target: &str) -> bool {
    target.eq_ignore_ascii_case("local")
}

pub fn load_config() -> Result<Config> {
    Ok(config_path()
        .as_deref()
        .map(read_config)
        .transpose()?
        .unwrap_or_default())
}

/// Resolves the detach key from `--detach-key` (`-d`), `ZREX_DETACH_KEY`,
/// `detach_key` in `config.toml`, or the default (`Ctrl-\`).
pub fn resolve_detach_key(flag: Option<&str>, env: Option<&str>) -> Result<DetachKey> {
    if let Some(raw) = flag {
        return raw.parse();
    }
    if let Some(raw) = env.filter(|value| !value.trim().is_empty()) {
        return raw.parse();
    }
    resolve_detach_key_in(&load_config()?, None, None)
}

pub(crate) fn resolve_detach_key_in(
    config: &Config,
    flag: Option<&str>,
    env: Option<&str>,
) -> Result<DetachKey> {
    if let Some(raw) = flag {
        return raw.parse();
    }
    if let Some(raw) = env.filter(|value| !value.trim().is_empty()) {
        return raw.parse();
    }
    match config
        .detach_key
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        Some(raw) => raw.parse(),
        None => Ok(DetachKey::default()),
    }
}

/// Resolves the picker layout from `ZREX_PICKER_LAYOUT`, `picker_layout` in
/// `config.toml`, or the default (`compact`).
pub fn resolve_picker_layout(env: Option<&str>) -> Result<PickerLayout> {
    if let Some(raw) = env.filter(|value| !value.trim().is_empty()) {
        return raw.parse();
    }
    resolve_picker_layout_in(&load_config()?, None)
}

pub(crate) fn resolve_picker_layout_in(config: &Config, env: Option<&str>) -> Result<PickerLayout> {
    if let Some(raw) = env.filter(|value| !value.trim().is_empty()) {
        return raw.parse();
    }
    match config
        .picker_layout
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        Some(raw) => raw.parse(),
        None => Ok(PickerLayout::default()),
    }
}

/// Resolves whether remote `client.url.open` requests are permitted from
/// `ZREX_ALLOW_REMOTE_OPEN`, `allow_remote_open` in `config.toml`, or the
/// default (`true`).
pub fn resolve_allow_remote_open(env: Option<&str>) -> Result<bool> {
    if let Some(raw) = env.filter(|value| !value.trim().is_empty()) {
        return parse_bool_setting("ZREX_ALLOW_REMOTE_OPEN", raw);
    }
    resolve_allow_remote_open_in(&load_config()?, None)
}

pub(crate) fn resolve_allow_remote_open_in(config: &Config, env: Option<&str>) -> Result<bool> {
    if let Some(raw) = env.filter(|value| !value.trim().is_empty()) {
        return parse_bool_setting("ZREX_ALLOW_REMOTE_OPEN", raw);
    }
    Ok(config.allow_remote_open.unwrap_or(true))
}

fn parse_bool_setting(name: &str, raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => bail!("invalid {name} value `{raw}`; use true or false"),
    }
}

pub fn load_saved_servers(command: &str) -> Result<SavedServers> {
    Ok(parse_saved_servers(&load_config()?, command))
}

pub fn parse_saved_servers(config: &Config, command: &str) -> SavedServers {
    let configured = config.servers.len();
    let mut servers = Vec::with_capacity(configured);
    for (name, address) in &config.servers {
        if is_builtin_local(name) {
            eprintln!("zrex {command}: ignoring reserved server name `local`");
            continue;
        }
        match address.parse() {
            Ok(address) => servers.push(Server {
                name: name.clone(),
                address,
            }),
            Err(error) => eprintln!(
                "zrex {command}: {}: {}",
                clean_one_line(name),
                clean_one_line(&format!("{error:#}"))
            ),
        }
    }
    SavedServers {
        servers,
        configured,
    }
}

/// Resolves a `--server` / `REX_SERVER` value as a saved server name from
/// `config.toml`, `local`, or a direct server address. Explicit URLs containing
/// `://` are parsed without reading `config.toml`.
pub async fn resolve_server(target: &str) -> Result<ResolvedServer> {
    if target.is_empty() || target.contains("://") {
        return Ok(ResolvedServer {
            server: Server {
                name: target.to_owned(),
                address: target.parse()?,
            },
            named: false,
        });
    }
    let config = load_config()?;
    resolve_server_in(&config, target).await
}

pub async fn resolve_server_in(config: &Config, target: &str) -> Result<ResolvedServer> {
    resolve_server_with(config, target, ServerAddress::local_or_loopback).await
}

pub(crate) async fn resolve_server_with<F, Fut>(
    config: &Config,
    target: &str,
    local: F,
) -> Result<ResolvedServer>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ServerAddress>,
{
    if !target.is_empty() && !target.contains("://") {
        if is_builtin_local(target) {
            return Ok(ResolvedServer {
                server: Server {
                    name: "local".to_owned(),
                    address: local().await,
                },
                named: true,
            });
        }
        if let Some(server) = lookup_saved_server(config, target)? {
            return Ok(ResolvedServer {
                server,
                named: true,
            });
        }
    }
    Ok(ResolvedServer {
        server: Server {
            name: target.to_owned(),
            address: target.parse()?,
        },
        named: false,
    })
}

fn lookup_saved_server(config: &Config, name: &str) -> Result<Option<Server>> {
    if let Some((key, raw)) = config.servers.get_key_value(name) {
        return Ok(Some(parse_named_server(key, raw)?));
    }
    let matches: Vec<_> = config
        .servers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .collect();
    match matches.as_slice() {
        [(key, raw)] => Ok(Some(parse_named_server(key, raw)?)),
        [] => Ok(None),
        many => {
            let names = many
                .iter()
                .map(|(key, _)| clean_one_line(key))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "ambiguous server name {}; matches: {names}",
                clean_one_line(name)
            );
        }
    }
}

fn parse_named_server(key: &str, raw: &str) -> Result<Server> {
    let address = raw
        .parse()
        .with_context(|| format!("invalid address for saved server {}", clean_one_line(key)))?;
    Ok(Server {
        name: key.to_owned(),
        address,
    })
}

fn config_path() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".config")))
        .map(|dir| dir.join("zrex/config.toml"))
}

fn read_config(path: &Path) -> Result<Config> {
    match fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("invalid {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_config_parses_servers_and_handles_missing_file() {
        let missing = env::temp_dir().join(format!("zrex-missing-{}.toml", std::process::id()));
        assert!(read_config(&missing).unwrap().servers.is_empty());

        let path = env::temp_dir().join(format!("zrex-config-{}.toml", std::process::id()));
        fs::write(
            &path,
            "[servers]\noffice = \"https://office.example\"\nlab = \"http://127.0.0.1:7297\"\n",
        )
        .unwrap();
        let config = read_config(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(config.servers.len(), 2);
        assert_eq!(config.servers["office"], "https://office.example");
        assert_eq!(config.servers["lab"], "http://127.0.0.1:7297");
    }

    fn sample_config(entries: &[(&str, &str)]) -> Config {
        Config {
            detach_key: None,
            picker_layout: None,
            allow_remote_open: None,
            servers: entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn parses_and_resolves_detach_keys() {
        assert_eq!(DetachKey::default(), DetachKey::Ctrl(0x1c));
        assert_eq!(DetachKey::default().to_string(), "Ctrl-\\");
        assert_eq!(DetachKey::None.to_string(), "none");

        for (raw, expected) in [
            ("ctrl-\\", DetachKey::Ctrl(0x1c)),
            ("CTRL+\\", DetachKey::Ctrl(0x1c)),
            ("c-\\", DetachKey::Ctrl(0x1c)),
            ("^\\", DetachKey::Ctrl(0x1c)),
            ("ctrl-backslash", DetachKey::Ctrl(0x1c)),
            ("ctrl-]", DetachKey::Ctrl(0x1d)),
            ("^]", DetachKey::Ctrl(0x1d)),
            ("ctrl-a", DetachKey::Ctrl(0x01)),
            ("Ctrl-Z", DetachKey::Ctrl(0x1a)),
            ("ctrl-@", DetachKey::Ctrl(0x00)),
            ("ctrl-space", DetachKey::Ctrl(0x00)),
            ("ctrl-^", DetachKey::Ctrl(0x1e)),
            ("ctrl-6", DetachKey::Ctrl(0x1e)),
            ("ctrl-_", DetachKey::Ctrl(0x1f)),
            ("none", DetachKey::None),
            ("OFF", DetachKey::None),
            ("disabled", DetachKey::None),
        ] {
            assert_eq!(
                raw.parse::<DetachKey>().unwrap(),
                expected,
                "failed to parse `{raw}`"
            );
        }

        assert!(
            "ctrl-["
                .parse::<DetachKey>()
                .unwrap_err()
                .to_string()
                .contains("escape")
        );
        assert!("^[".parse::<DetachKey>().is_err());
        assert!("".parse::<DetachKey>().is_err());
        assert!("alt-x".parse::<DetachKey>().is_err());
        assert!("ctrl-1".parse::<DetachKey>().is_err());

        let mut cfg = Config::default();
        assert_eq!(
            resolve_detach_key_in(&cfg, None, None).unwrap(),
            DetachKey::Ctrl(0x1c)
        );
        cfg.detach_key = Some("ctrl-]".to_owned());
        assert_eq!(
            resolve_detach_key_in(&cfg, None, None).unwrap(),
            DetachKey::Ctrl(0x1d)
        );
        assert_eq!(
            resolve_detach_key_in(&cfg, None, Some("  ")).unwrap(),
            DetachKey::Ctrl(0x1d)
        );
        assert_eq!(
            resolve_detach_key_in(&cfg, None, Some("ctrl-^")).unwrap(),
            DetachKey::Ctrl(0x1e)
        );
        assert_eq!(
            resolve_detach_key_in(&cfg, Some("none"), Some("ctrl-^")).unwrap(),
            DetachKey::None
        );

        let parsed: Config = toml::from_str(
            "detach_key = \"ctrl-]\"\n[servers]\noffice = \"https://office.example\"\n",
        )
        .unwrap();
        assert_eq!(parsed.detach_key.as_deref(), Some("ctrl-]"));
    }

    #[tokio::test]
    async fn resolves_saved_server_aliases_local_and_direct_addresses() {
        let config = sample_config(&[
            ("mac", "https://my-mac.tail.ts.net"),
            ("Office", "http://10.0.0.5:7297"),
            ("broken", "ftp://bad.example"),
        ]);
        let fake_local = || async { ServerAddress::unix(PathBuf::from("/tmp/local.sock")) };

        // Exact alias match.
        assert_eq!(
            resolve_server_with(&config, "mac", fake_local)
                .await
                .unwrap(),
            ResolvedServer {
                server: Server {
                    name: "mac".to_owned(),
                    address: "https://my-mac.tail.ts.net".parse().unwrap(),
                },
                named: true,
            }
        );

        // Case-insensitive alias match keeps canonical config name.
        assert_eq!(
            resolve_server_with(&config, "office", fake_local)
                .await
                .unwrap(),
            ResolvedServer {
                server: Server {
                    name: "Office".to_owned(),
                    address: "http://10.0.0.5:7297".parse().unwrap(),
                },
                named: true,
            }
        );

        // Built-in `local` alias when not configured in config.toml.
        assert_eq!(
            resolve_server_with(&config, "local", fake_local)
                .await
                .unwrap(),
            ResolvedServer {
                server: Server {
                    name: "local".to_owned(),
                    address: ServerAddress::unix(PathBuf::from("/tmp/local.sock")),
                },
                named: true,
            }
        );

        // A saved alias cannot redirect an explicit local command.
        let custom_local = sample_config(&[("local", "http://127.0.0.1:9999")]);
        assert_eq!(
            resolve_server_with(&custom_local, "local", fake_local)
                .await
                .unwrap(),
            ResolvedServer {
                server: Server {
                    name: "local".to_owned(),
                    address: fake_local().await,
                },
                named: true,
            }
        );

        // Explicit URL with scheme parses directly without matching aliases.
        assert_eq!(
            resolve_server_with(&config, "https://direct.example", fake_local)
                .await
                .unwrap(),
            ResolvedServer {
                server: Server {
                    name: "https://direct.example".to_owned(),
                    address: "https://direct.example".parse().unwrap(),
                },
                named: false,
            }
        );

        // Explicit ssh:// URL parses directly without matching aliases.
        assert_eq!(
            resolve_server_with(
                &config,
                "ssh://alice@build.example/run/rex/server.sock",
                fake_local
            )
            .await
            .unwrap(),
            ResolvedServer {
                server: Server {
                    name: "ssh://alice@build.example/run/rex/server.sock".to_owned(),
                    address: "ssh://alice@build.example/run/rex/server.sock"
                        .parse()
                        .unwrap(),
                },
                named: false,
            }
        );

        // Bare host:port not in config falls back to ServerAddress parsing.
        assert_eq!(
            resolve_server_with(&config, "127.0.0.1:7297", fake_local)
                .await
                .unwrap(),
            ResolvedServer {
                server: Server {
                    name: "127.0.0.1:7297".to_owned(),
                    address: "http://127.0.0.1:7297".parse().unwrap(),
                },
                named: false,
            }
        );

        // Invalid address on the requested saved server surfaces a clear error.
        let err = resolve_server_with(&config, "broken", fake_local)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("saved server broken"));

        // Empty target errors cleanly.
        assert!(resolve_server_with(&config, "", fake_local).await.is_err());

        // Ambiguous case-insensitive match fails instead of silently picking one.
        let ambiguous = sample_config(&[
            ("mac", "https://mac1.example"),
            ("Mac", "https://mac2.example"),
        ]);
        let err = resolve_server_with(&ambiguous, "MAC", fake_local)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("ambiguous server name"));
        // Exact match still wins over case-insensitive collision.
        assert_eq!(
            resolve_server_with(&ambiguous, "mac", fake_local)
                .await
                .unwrap()
                .server
                .address,
            "https://mac1.example".parse().unwrap()
        );
    }

    #[tokio::test]
    async fn normalizes_saved_server_addresses_and_rejects_malformed_urls() {
        let config = sample_config(&[
            ("local", "http://127.0.0.1:9999"),
            ("LOCAL", "https://ignored.example"),
            ("office", "https://OFFICE.EXAMPLE:443/"),
            ("loopback", "http://127.0.0.1:7297/"),
            ("bad_space", "http://bad host"),
            ("bad_port", "http://:7297"),
        ]);

        let saved = parse_saved_servers(&config, "ls");
        assert_eq!(saved.configured, 6);
        assert_eq!(
            saved.servers,
            vec![
                Server {
                    name: "loopback".to_owned(),
                    address: "127.0.0.1:7297".parse().unwrap(),
                },
                Server {
                    name: "office".to_owned(),
                    address: "https://office.example".parse().unwrap(),
                },
            ]
        );

        let fake_local = || async { "http://127.0.0.1:7297".parse().unwrap() };
        let resolved = resolve_server_with(&config, "office", fake_local)
            .await
            .unwrap();
        let direct = resolve_server_with(&config, "https://office.example", fake_local)
            .await
            .unwrap();
        assert_eq!(resolved.server.address, direct.server.address);
    }

    #[test]
    fn parses_and_resolves_picker_layout() {
        assert_eq!(
            "compact".parse::<PickerLayout>().unwrap(),
            PickerLayout::Compact
        );
        assert_eq!(
            "  TREE  ".parse::<PickerLayout>().unwrap(),
            PickerLayout::Tree
        );
        assert_eq!(PickerLayout::Compact.toggle(), PickerLayout::Tree);
        assert_eq!(PickerLayout::Tree.toggle(), PickerLayout::Compact);
        assert!("flat".parse::<PickerLayout>().is_err());

        let default_cfg = Config::default();
        assert_eq!(
            resolve_picker_layout_in(&default_cfg, None).unwrap(),
            PickerLayout::Compact
        );
        assert_eq!(
            resolve_picker_layout_in(&default_cfg, Some("tree")).unwrap(),
            PickerLayout::Tree
        );

        let tree_cfg = Config {
            picker_layout: Some("tree".to_owned()),
            ..Config::default()
        };
        assert_eq!(
            resolve_picker_layout_in(&tree_cfg, None).unwrap(),
            PickerLayout::Tree
        );
        // Blank env falls through to config; non-empty env overrides config.
        assert_eq!(
            resolve_picker_layout_in(&tree_cfg, Some("   ")).unwrap(),
            PickerLayout::Tree
        );
        assert_eq!(
            resolve_picker_layout_in(&tree_cfg, Some("compact")).unwrap(),
            PickerLayout::Compact
        );
    }

    #[test]
    fn resolves_allow_remote_open_from_env_and_config() {
        let default_cfg = Config::default();
        assert!(resolve_allow_remote_open_in(&default_cfg, None).unwrap());
        assert!(!resolve_allow_remote_open_in(&default_cfg, Some("false")).unwrap());
        assert!(!resolve_allow_remote_open_in(&default_cfg, Some("0")).unwrap());
        assert!(resolve_allow_remote_open_in(&default_cfg, Some("yes")).unwrap());
        assert!(resolve_allow_remote_open_in(&default_cfg, Some("maybe")).is_err());

        let disabled_cfg = Config {
            allow_remote_open: Some(false),
            ..Config::default()
        };
        assert!(!resolve_allow_remote_open_in(&disabled_cfg, None).unwrap());
        assert!(!resolve_allow_remote_open_in(&disabled_cfg, Some("  ")).unwrap());
        assert!(resolve_allow_remote_open_in(&disabled_cfg, Some("1")).unwrap());
    }
}
