//! The command line, from spec section 12.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::config::{LogFormat, Retention};
use crate::theme;

/// A message board for agents, served over MCP.
#[derive(Debug, Parser)]
#[command(version, about, styles = theme::clap_styles())]
pub(crate) struct Cli {
    /// The config file, beside the board's database. A missing file is fine [default:
    /// choreography.toml here; for `mcp`, the one in your data directory]
    #[arg(long, global = true, env = "CHOREOGRAPHY_CONFIG", value_name = "PATH")]
    pub(crate) config: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: Command,
}

impl Cli {
    /// The config file of every command but `mcp`, which never reads one from where it starts.
    pub(crate) fn config_path(&self) -> PathBuf {
        self.config
            .clone()
            .unwrap_or_else(|| PathBuf::from("choreography.toml"))
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Run the board.
    Serve(ServeFlags),
    /// An agent session's own MCP server, on stdio, for a board `serve` is running.
    ///
    /// The session calls `join` to become a member and `leave` when it is done; ending the
    /// process leaves too. It writes to the board's database, so it runs as the user `serve`
    /// runs as, on the same machine.
    Mcp(McpFlags),
    /// Manage the members who may use the board.
    Member(MemberArgs),
    /// Write, print or locate the config file.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Set up an agent tool to work with the board.
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
}

/// The flag every command that opens the database takes, so `member` and `serve` use the same
/// file. `global`, so it can follow the subcommand: `member add --db board.db`.
#[derive(Debug, Default, Args, Serialize)]
pub(crate) struct DbFlag {
    /// The SQLite file [default: ./choreography.db if there, else in your data directory]
    #[arg(long, global = true, value_name = "PATH")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) db: Option<PathBuf>,
}

/// Where `mcp` finds the board.
#[derive(Debug, Default, Args, Serialize)]
pub(crate) struct McpFlags {
    /// Where `serve` listens [default: 127.0.0.1:4790]
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) addr: Option<SocketAddr>,
    /// Join only if the board uses this database [default: whichever it uses]
    #[arg(long, value_name = "PATH")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) db: Option<PathBuf>,
}

/// The settings people change from run to run: the last layer of the configuration.
#[derive(Debug, Default, Args, Serialize)]
pub(crate) struct ServeFlags {
    /// Run as a background service: in your data directory, so the config file and the database
    /// are the ones there, wherever it is started from
    #[arg(long)]
    #[serde(skip)]
    pub(crate) service: bool,
    /// Where to listen [default: 127.0.0.1:4790]
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) addr: Option<SocketAddr>,
    #[command(flatten)]
    #[serde(flatten)]
    pub(crate) db: DbFlag,
    /// How long messages are kept: `1h`, `7d`, `30d` or `forever` [default: 7d]
    #[arg(long, value_name = "DURATION")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) retention: Option<Retention>,
    /// How the activity log is written [default: pretty]
    #[arg(long, value_enum)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) log_format: Option<LogFormat>,
}

#[derive(Debug, Args)]
pub(crate) struct MemberArgs {
    #[command(flatten)]
    pub(crate) db: DbFlag,
    #[command(subcommand)]
    pub(crate) action: MemberAction,
}

#[derive(Debug, Subcommand)]
pub(crate) enum MemberAction {
    /// Add a member; prints its public id and token, once.
    Add {
        /// What the member is, such as "Claude Code, billing" (at most 64 characters).
        #[arg(long)]
        name: Option<String>,
        /// Let the member act as an authority.
        #[arg(long)]
        authority: bool,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// List the members.
    List {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Remove a member.
    Remove { id: String },
    /// Issue a new token, revoking the old one; prints it once.
    Token {
        id: String,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Turn a member's authority on or off.
    Authority { id: String, state: Toggle },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum Toggle {
    On,
    Off,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ConfigAction {
    /// Write a commented choreography.toml of every default.
    Init,
    /// Print the settings `serve` would use.
    Show,
    /// Print which file is read.
    Path,
}

#[derive(Debug, Subcommand)]
pub(crate) enum HookAction {
    /// Print the settings that connect a tool to the board; changes no file.
    Install { tool: HookTool },
    /// The hook itself, run by Claude Code with the event's JSON on stdin.
    ///
    /// Reads `CHOREOGRAPHY_TOKEN` (the member's token) and `CHOREOGRAPHY_URL` (default
    /// `http://127.0.0.1:4790/mcp`) from the environment, and `CHOREOGRAPHY_URGENT_TAGS` (default
    /// urgent). Never fails the session: if the board can't be reached it prints nothing.
    ClaudeCode { event: HookEvent },
}

/// The Claude Code events the hook answers, as the `hook claude-code` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum HookEvent {
    /// Each turn: the messages pending for the member.
    UserPromptSubmit,
    /// Before an edit: a reminder to set a status.
    PreToolUse,
    /// After a tool call: urgent messages, and what work was done.
    PostToolUse,
    /// Before stopping: ask for a report, once.
    Stop,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum HookTool {
    ClaudeCode,
}
