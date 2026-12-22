use std::process::{Command, Stdio};

use anyhow::{Result, bail};

pub fn open_url(url: &str, browser_env: Option<&str>) -> Result<()> {
    validate_browser_url(url)?;
    launch_browser(url, browser_env)
}

/// Opens a URL that a Rex client asked this machine to show, such as from
/// `rex open`. Only safe interactive schemes (`http`, `https`, `mailto`) are
/// permitted from remote requests.
pub fn open_client_url(url: &str, browser_env: Option<&str>) -> Result<()> {
    validate_client_url(url)?;
    launch_browser(url, browser_env)
}

const MAX_CONCURRENT_OPENERS: usize = 16;
static OPENER_SLOTS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_OPENERS);

fn launch_browser(url: &str, browser_env: Option<&str>) -> Result<()> {
    let permit = OPENER_SLOTS
        .try_acquire()
        .map_err(|_| anyhow::anyhow!("too many browser opener processes already running"))?;
    let candidates = build_browser_commands(url, browser_env);
    let mut last_error = None;
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        for (program, args) in candidates {
            match tokio::process::Command::new(&program)
                .args(&args)
                // A Rex terminal sets BROWSER to rex-open, and an opener such as
                // xdg-open falls back to $BROWSER when it finds no handler, which
                // would send the URL straight back to a Rex server.
                .env_remove("BROWSER")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    // An attach loop lives for hours, so reap the opener instead of
                    // leaving a zombie for the session's lifetime.
                    handle.spawn(async move {
                        let _permit = permit;
                        let _ = child.wait().await;
                    });
                    return Ok(());
                }
                Err(err) => {
                    last_error = Some(format!("{program}: {err}"));
                }
            }
        }
    } else {
        for (program, args) in candidates {
            match Command::new(&program)
                .args(&args)
                .env_remove("BROWSER")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    std::thread::spawn(move || {
                        let _permit = permit;
                        let _ = child.wait();
                    });
                    return Ok(());
                }
                Err(err) => {
                    last_error = Some(format!("{program}: {err}"));
                }
            }
        }
    }

    match last_error {
        Some(err) => bail!("failed to open `{url}` ({err})"),
        None => bail!("no browser command available to open `{url}`"),
    }
}

fn validate_browser_url(url: &str) -> Result<()> {
    let Some((scheme, rest)) = url.split_once(':') else {
        bail!("refusing to open non-HTTP URL `{url}`");
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
        || !rest.starts_with("//")
        || rest.len() <= 2
    {
        bail!("refusing to open non-HTTP URL `{url}`");
    }
    validate_url_chars(url)
}

fn validate_client_url(url: &str) -> Result<()> {
    let Some((scheme, rest)) = url.split_once(':') else {
        bail!("refusing to open `{url}`, which has no URL scheme");
    };
    if !has_scheme(url) {
        bail!("refusing to open `{url}`, which has no URL scheme");
    }
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => {
            if !rest.starts_with("//") || rest.len() <= 2 {
                bail!("refusing to open malformed URL `{url}`");
            }
        }
        "mailto" => {
            if rest.is_empty() {
                bail!("refusing to open malformed URL `{url}`");
            }
        }
        _ => bail!("refusing to open disallowed URL scheme `{scheme}:`"),
    }
    validate_url_chars(url)
}

fn validate_url_chars(url: &str) -> Result<()> {
    if url.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        bail!("refusing to open malformed URL `{url}`");
    }
    #[cfg(target_os = "windows")]
    if url
        .chars()
        .any(|ch| matches!(ch, '&' | '|' | '^' | '%' | '<' | '>' | '"' | ';' | '`'))
    {
        bail!("refusing to open URL with unsafe shell characters `{url}`");
    }
    Ok(())
}

/// A scheme keeps a URL from being read as an option by the program that
/// opens it, such as one starting with a dash.
fn has_scheme(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    !rest.is_empty()
        && scheme.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

fn build_browser_commands(url: &str, browser_env: Option<&str>) -> Vec<(String, Vec<String>)> {
    let mut commands = Vec::new();
    if let Some(raw) = browser_env {
        for entry in raw.split(':') {
            if let Some(cmd) = parse_browser_entry(entry, url) {
                // A Rex terminal sets BROWSER to rex-open, which would send
                // the URL back through a Rex server to be opened again.
                if is_rex_client(&cmd.0) {
                    continue;
                }
                commands.push(cmd);
            }
        }
    }
    if commands.is_empty() {
        commands.push(default_os_opener(url));
    }
    commands
}

fn is_rex_client(program: &str) -> bool {
    matches!(
        std::path::Path::new(program)
            .file_name()
            .and_then(|name| name.to_str()),
        Some("rex" | "rex-open" | "zrex")
    )
}

fn parse_browser_entry(entry: &str, url: &str) -> Option<(String, Vec<String>)> {
    let mut parts = entry.split_whitespace();
    let program = parts.next()?.to_owned();
    let mut substituted = false;
    let mut args = Vec::new();
    for part in parts {
        if part.contains("%s") {
            args.push(part.replace("%s", url));
            substituted = true;
        } else {
            args.push(part.to_owned());
        }
    }
    if !substituted {
        args.push(url.to_owned());
    }
    Some((program, args))
}

fn default_os_opener(url: &str) -> (String, Vec<String>) {
    #[cfg(target_os = "macos")]
    {
        ("open".to_owned(), vec![url.to_owned()])
    }
    #[cfg(target_os = "windows")]
    {
        (
            "cmd".to_owned(),
            vec![
                "/C".to_owned(),
                "start".to_owned(),
                String::new(),
                url.to_owned(),
            ],
        )
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        ("xdg-open".to_owned(), vec![url.to_owned()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_command_parsing() {
        let cmds = build_browser_commands(
            "http://127.0.0.1:8080/app",
            Some("firefox --new-tab %s:chromium --app=%s:google-chrome"),
        );
        assert_eq!(
            cmds,
            vec![
                (
                    "firefox".to_owned(),
                    vec![
                        "--new-tab".to_owned(),
                        "http://127.0.0.1:8080/app".to_owned(),
                    ],
                ),
                (
                    "chromium".to_owned(),
                    vec!["--app=http://127.0.0.1:8080/app".to_owned()],
                ),
                (
                    "google-chrome".to_owned(),
                    vec!["http://127.0.0.1:8080/app".to_owned()],
                ),
            ]
        );
    }

    #[test]
    fn browser_command_skips_empty_entries_and_falls_back_to_os_opener() {
        let cmds = build_browser_commands("http://127.0.0.1:3000", Some(":  :firefox:"));
        assert_eq!(
            cmds,
            vec![(
                "firefox".to_owned(),
                vec!["http://127.0.0.1:3000".to_owned()]
            )]
        );

        let fallback = build_browser_commands("http://127.0.0.1:3000", Some(" : "));
        assert_eq!(fallback, vec![default_os_opener("http://127.0.0.1:3000")]);

        let none = build_browser_commands("http://127.0.0.1:3000", None);
        assert_eq!(none, vec![default_os_opener("http://127.0.0.1:3000")]);
    }

    #[test]
    fn client_urls_require_allowlisted_scheme() {
        assert!(validate_client_url("https://example.com/a").is_ok());
        assert!(validate_client_url("HTTP://example.com/a").is_ok());
        assert!(validate_client_url("mailto:someone@example.com").is_ok());
        assert!(validate_client_url("file:///tmp/report.pdf").is_err());
        assert!(validate_client_url("smb://host/share").is_err());
        assert!(validate_client_url("ssh://host").is_err());
        assert!(validate_client_url("javascript:alert(1)").is_err());
        assert!(validate_client_url("http:missing-slashes").is_err());
        assert!(validate_client_url("--version").is_err());
        assert!(validate_client_url("example.com").is_err());
        assert!(validate_client_url("mailto:").is_err());
        assert!(validate_client_url("https://example.com/a b").is_err());
        assert!(validate_client_url("https://example.com/a\n").is_err());
        assert!(validate_browser_url("HTTP://127.0.0.1:8080/").is_ok());
        assert!(validate_browser_url("mailto:someone@example.com").is_err());
    }

    #[test]
    fn browser_env_leaves_out_rex_clients_that_would_loop_back() {
        let cmds = build_browser_commands(
            "https://example.com",
            Some("/usr/bin/rex-open:firefox %s:rex"),
        );
        assert_eq!(
            cmds,
            vec![("firefox".to_owned(), vec!["https://example.com".to_owned()])]
        );

        let rex_only = build_browser_commands("https://example.com", Some("rex-open"));
        assert_eq!(rex_only, vec![default_os_opener("https://example.com")]);
    }
}
