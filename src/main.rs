//! `choreography`: a message board for agents, served over MCP. See `docs/spec.md`.

mod app;
mod auth;
mod cli;
mod clock;
mod config;
mod credential;
mod db;
mod delivery;
mod events;
mod follow;
mod group;
mod hook;
mod mcp;
mod member;
mod member_command;
mod mention;
mod message;
mod rate_limit;
mod registry;
mod retention;
mod search;
mod serve;
mod session;
mod status;
mod telemetry;
mod theme;
#[cfg(feature = "web")]
mod web;

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;

use crate::cli::{Cli, Command, ConfigAction, HookAction};
use crate::config::Config;

fn main() -> ExitCode {
    match execute(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        // A closed pipe, as in `choreography config show | head`, isn't an error: the reader has
        // what it wanted.
        Err(error) if is_broken_pipe(&error) => ExitCode::SUCCESS,
        Err(error) => {
            let bad = theme::BAD;
            let _ = writeln!(anstream::stderr(), "{bad}error:{bad:#} {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Runs the command. Logging and tracing start before the async runtime does (the trace exporter's
/// HTTP client has its own thread), and the traces are flushed after it has stopped.
fn execute(cli: Cli) -> Result<()> {
    let mut telemetry = None;
    let mut serving = None;
    if let Command::Serve(flags) = &cli.command {
        // Before the runtime has threads: every relative path after this is in the data directory.
        if flags.service {
            enter_data_dir()?;
        }
        let config = Config::load(&cli.config_path(), flags)?;
        telemetry = Some(telemetry::init(config.log_format)?);
        serving = Some(config);
    }
    let is_mcp = matches!(cli.command, Command::Mcp(_));
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")
        .and_then(|runtime| {
            let result = runtime.block_on(run(cli, serving));
            // After a signal, `mcp` still has a read of stdin that only its client can end.
            if is_mcp {
                runtime.shutdown_background();
            }
            result
        });
    if let Some(telemetry) = telemetry {
        telemetry.shutdown();
    }
    result
}

fn enter_data_dir() -> Result<()> {
    let directory = config::data_dir().context("there is no home directory")?;
    db::create_private_dir(&directory)
        .and_then(|()| std::env::set_current_dir(&directory))
        .with_context(|| format!("entering {}", directory.display()))
}

async fn run(cli: Cli, serving: Option<Config>) -> Result<()> {
    let path = cli.config_path();
    match cli.command {
        Command::Config { action } => config_command(&action, &path),
        Command::Serve(_) => serve::run(&serving.expect("loaded before the runtime")).await,
        Command::Mcp(flags) => session::run(cli.config.as_deref(), flags).await,
        Command::Member(args) => member_command::run(&args, &path).await,
        Command::Hook { action } => hook_command(&action).await,
    }
}

/// `hook install` prints the settings; `hook claude-code` is the hook, which never fails: what
/// goes wrong is one line on stderr, with nothing on stdout, so the session carries on.
async fn hook_command(action: &HookAction) -> Result<()> {
    match action {
        HookAction::Install { tool: _ } => {
            let settings = serde_json::to_string_pretty(&hook::claude_code_settings())?;
            writeln!(anstream::stdout(), "{settings}")?;
            writeln!(
                anstream::stderr(),
                "{} add the \"hooks\" above to {} (this project) or {} (every project); the hook \
                 reads the member's token from ${} and the board's address from ${} (default \
                 http://127.0.0.1:4790/mcp). Nothing was changed.",
                theme::paint(theme::GOOD, "✓"),
                theme::paint(theme::INFO, ".claude/settings.json"),
                theme::paint(theme::INFO, "~/.claude/settings.json"),
                hook::TOKEN_VAR,
                hook::URL_VAR,
            )?;
        }
        HookAction::ClaudeCode { event } => {
            let mut input = String::new();
            let read = io::stdin()
                .take(hook::max_input())
                .read_to_string(&mut input)
                .context("reading the hook input");
            let result = match read {
                Ok(_) => hook::run(*event, &input).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(Some(output)) => writeln!(anstream::stdout(), "{output}")?,
                Ok(None) => {}
                Err(error) => {
                    let warn = theme::WARN;
                    writeln!(
                        anstream::stderr(),
                        "{warn}choreography hook:{warn:#} {error:#}; carrying on without the board"
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// Whether a write failed because whoever reads the output has stopped.
fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>())
        .any(|cause| cause.kind() == io::ErrorKind::BrokenPipe)
}

fn config_command(action: &ConfigAction, path: &Path) -> Result<()> {
    match action {
        ConfigAction::Path => writeln!(anstream::stdout(), "{}", path.display())?,
        ConfigAction::Show => {
            let config = Config::load(path, &cli::ServeFlags::default())?;
            let text = toml::to_string(&config).context("printing the configuration")?;
            write!(anstream::stdout(), "{text}")?;
        }
        ConfigAction::Init => {
            // `create_new` refuses an existing file atomically, so two inits can't both write.
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|error| match error.kind() {
                    io::ErrorKind::AlreadyExists => {
                        anyhow::anyhow!("{} already exists", path.display())
                    }
                    _ => anyhow::Error::new(error).context(format!("writing {}", path.display())),
                })?;
            file.write_all(config::TEMPLATE.as_bytes())
                .with_context(|| format!("writing {}", path.display()))?;
            writeln!(
                anstream::stderr(),
                "{} {}",
                theme::paint(theme::GOOD, "✓ Wrote"),
                theme::paint(theme::INFO, path.display())
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io;

    #[test]
    fn only_a_closed_pipe_ends_quietly() {
        let closed = anyhow::Error::from(io::Error::from(io::ErrorKind::BrokenPipe));
        assert!(super::is_broken_pipe(
            &closed.context("printing the config")
        ));
        let full = anyhow::Error::from(io::Error::from(io::ErrorKind::StorageFull));
        assert!(!super::is_broken_pipe(&full));
        assert!(!super::is_broken_pipe(&anyhow::anyhow!("not an io error")));
    }
}
