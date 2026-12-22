mod app;
mod cli;
mod completion;
mod config;
mod discovery;
mod forward;
mod fs_util;
mod list;
mod picker;
mod rex;
mod session;
mod text;

use std::env;
use std::process::ExitCode;

use anyhow::Result;

use crate::cli::{Command, USAGE, parse_args};
use crate::completion::{CompletionMode, InstallEnv, complete, install_completion};
use crate::config::ServerConfig;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("Error: {err:?}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<ExitCode> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let _transport_guard = rex::transport::ShutdownGuard;

    let mut args = env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("__complete") {
        complete(args).await;
        return Ok(ExitCode::SUCCESS);
    }
    let (server_config, command) =
        parse_args(first.into_iter().chain(args), env::var("REX_SERVER").ok())?;

    match command {
        Command::Help => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Version => {
            println!("zrex {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        Command::List => {
            list::list(&server_config).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Pick { detach_key } => {
            let detach_key = config::resolve_detach_key(
                detach_key.as_deref(),
                env::var("ZREX_DETACH_KEY").ok().as_deref(),
            )?;
            let layout =
                config::resolve_picker_layout(env::var("ZREX_PICKER_LAYOUT").ok().as_deref())?;
            picker::run(&server_config, detach_key, layout).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Attach {
            target,
            window,
            block,
            detach_key,
        } => {
            let detach_key = config::resolve_detach_key(
                detach_key.as_deref(),
                env::var("ZREX_DETACH_KEY").ok().as_deref(),
            )?;
            app::attach(&server_config, target, window, block, detach_key).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Forward(cmd) => forward::run(&server_config, cmd).await,
        Command::Kill { target } => {
            kill(&server_config, &target).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Completion { shell, mode } => {
            match mode {
                CompletionMode::Print => {
                    print!("{}", shell.script());
                }
                CompletionMode::Install { dir } => {
                    let message =
                        install_completion(shell, dir.as_deref(), &InstallEnv::from_env())?;
                    println!("{message}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Unknown(other) => {
            eprintln!("unknown command {other}\n\n{USAGE}");
            Ok(ExitCode::from(2))
        }
    }
}

async fn kill(server_config: &ServerConfig, target: &str) -> Result<()> {
    let (_addr, mut ctrl, _events) = server_config.connect().await?;
    let id = session::pick(&mut ctrl, Some(target)).await?;
    session::attach(&mut ctrl, &id).await?;
    session::destroy(&mut ctrl, &id).await?;
    println!("destroyed {id}");
    Ok(())
}
