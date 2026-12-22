//! `choreography mcp`: one agent session's MCP server, on stdio.
//!
//! It adds `join` and `leave` to the board's tools and forwards the rest to the running `serve`
//! over `/mcp`. `join` adds a member straight to the board's database, as `member add` does, so
//! whoever can write that file can join; there is no HTTP endpoint for it, and it never grants
//! authority. The token stays in this process: it is never printed, logged or returned. `leave`,
//! the end of stdin and a signal all sign the member out.
//!
//! stdout carries the protocol, so nothing else is ever written to it.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RunningService, ServiceError};
use rmcp::{ErrorData, RoleClient, RoleServer, ServerHandler, ServiceExt as _};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use crate::cli::McpFlags;
use crate::clock::Clock;
use crate::config::Config;
use crate::{db, hook, mcp, member};

const PREAMBLE: &str = include_str!("session_instructions.md").trim_ascii_end();

/// How long to wait for the board to take a connection.
const REACH: Duration = Duration::from_secs(3);
/// How long a forwarded call may take.
const DEADLINE: Duration = Duration::from_secs(30);

/// Serves stdio until it closes or a signal arrives, then signs the member out.
pub(crate) async fn run(config_path: &Path, flags: McpFlags) -> Result<()> {
    // A bad setting fails now, not at `join`.
    Config::load(config_path, &flags)?;
    let session = Session {
        config_path: config_path.to_owned(),
        flags: Arc::new(flags),
        state: Arc::default(),
    };
    // Watched from before the first request, so no signal can end the process with a member in it.
    let signal = signal()?;
    let serving = async {
        let running = session.clone().serve(rmcp::transport::stdio()).await?;
        running.waiting().await?;
        anyhow::Ok(())
    };
    let served = tokio::select! {
        served = serving => served,
        () = signal => Ok(()),
    };
    session.close().await?;
    served.context("serving MCP on stdio")
}

/// Resolves on the first signal that asks the process to end.
#[cfg(unix)]
fn signal() -> Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let watch = |kind| signal(kind).context("watching for signals");
    let mut interrupt = watch(SignalKind::interrupt())?;
    let mut terminate = watch(SignalKind::terminate())?;
    let mut hangup = watch(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
        }
    })
}

#[cfg(not(unix))]
fn signal() -> Result<impl Future<Output = ()>> {
    Ok(async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    })
}

#[derive(Clone)]
struct Session {
    config_path: PathBuf,
    flags: Arc<McpFlags>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    joined: Option<Arc<Joined>>,
    /// The process is ending: nobody may join now, as nothing would sign them out.
    closed: bool,
}

/// The member this session is, and its connection to the board.
struct Joined {
    id: String,
    pool: SqlitePool,
    client: RunningService<RoleClient, ()>,
}

/// Why a call was refused here, before or instead of reaching the board.
struct Refusal {
    code: &'static str,
    message: String,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn not_joined() -> Self {
        Self::new(
            "not_joined",
            "you have not joined the board: call `join` with a short name first",
        )
    }

    /// The same shape as the board's own refusals.
    fn result(self) -> CallToolResult {
        CallToolResult::structured_error(json!({ "code": self.code, "message": self.message }))
    }
}

/// A failure of this machine's board, such as a database that can't be written.
fn failed(error: &anyhow::Error) -> ErrorData {
    ErrorData::internal_error(format!("{error:#}"), None)
}

/// Where `serve` listening on `addr` is reached from this machine.
fn reachable(addr: SocketAddr) -> SocketAddr {
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, addr.port())
}

fn no_board(addr: SocketAddr) -> Refusal {
    Refusal::new(
        "unavailable",
        format!(
            "no choreography board is answering at {addr}: start it with `brew services start \
             choreography` or `choreography serve`, then try again"
        ),
    )
}

impl Session {
    async fn join(&self, name: &str) -> Result<Result<CallToolResult, Refusal>> {
        let name = match member::check_name(name) {
            Ok(name) => name,
            Err(error) => return Ok(Err(Refusal::new("invalid", error.to_string()))),
        };
        let mut state = self.state.lock().await;
        if state.closed {
            return Ok(Err(Refusal::new("unavailable", "the session is ending")));
        }
        if let Some(joined) = &state.joined {
            return Ok(Err(Refusal::new(
                "invalid",
                format!("you have already joined as {}; `leave` first", joined.id),
            )));
        }
        let (config, databases) = Config::load_with_databases(&self.config_path, &*self.flags)?;
        let addr = reachable(config.addr);
        if !matches!(
            tokio::time::timeout(REACH, TcpStream::connect(addr)).await,
            Ok(Ok(_))
        ) {
            return Ok(Err(no_board(addr)));
        }
        let url = format!("http://{addr}/mcp");
        // Only the database `serve` uses gives a token it accepts: that is how it is known.
        for database in &databases {
            let pool = db::open(database).await?;
            let mut conn = pool.acquire().await?;
            let (member, token) =
                member::add(&mut conn, Clock::System.now(), Some(name), false).await?;
            let connected = tokio::time::timeout(DEADLINE, hook::connect(&url, token.expose()))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|connected| connected);
            let Ok(client) = connected else {
                member::remove(&mut conn, Clock::System.now(), &member.id).await?;
                continue;
            };
            drop(conn);
            let result = CallToolResult::structured(json!({
                "id": member.id,
                "name": member.name,
                "next": "call `board` to see who is here, and `leave` when you are finished",
            }));
            state.joined = Some(Arc::new(Joined {
                id: member.id,
                pool,
                client,
            }));
            return Ok(Ok(result));
        }
        let tried = if databases.is_empty() {
            config.db.display().to_string()
        } else {
            let tried: Vec<String> = databases.iter().map(|d| d.display().to_string()).collect();
            tried.join(" or ")
        };
        Ok(Err(Refusal::new(
            "unavailable",
            format!(
                "the board at {addr} does not use the database {tried}: give `choreography mcp` \
                 the same `--db` as `choreography serve`"
            ),
        )))
    }

    /// Signs the member out, if there is one; its id.
    async fn sign_out(state: &mut State) -> Result<Option<String>> {
        let Some(joined) = &state.joined else {
            return Ok(None);
        };
        let mut conn = joined.pool.acquire().await?;
        member::leave(&mut conn, Clock::System.now(), &joined.id).await?;
        Ok(state.joined.take().map(|joined| joined.id.clone()))
    }

    async fn leave(&self) -> Result<Result<CallToolResult, Refusal>> {
        let mut state = self.state.lock().await;
        Ok(match Self::sign_out(&mut state).await? {
            Some(id) => Ok(CallToolResult::structured(json!({ "left": id }))),
            None => Err(Refusal::not_joined()),
        })
    }

    async fn close(&self) -> Result<()> {
        let mut state = self.state.lock().await;
        state.closed = true;
        Self::sign_out(&mut state).await.map(drop)
    }

    /// The board's answer to one of its tools, called as this session's member.
    async fn forward(
        &self,
        tool: String,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(joined) = self.state.lock().await.joined.clone() else {
            return Ok(Refusal::not_joined().result());
        };
        let mut params = CallToolRequestParams::new(tool);
        params.arguments = arguments;
        let error = match tokio::time::timeout(DEADLINE, joined.client.call_tool(params)).await {
            Ok(Ok(result)) => return Ok(result),
            Ok(Err(ServiceError::McpError(error))) => return Err(error),
            Ok(Err(error)) => anyhow!(error),
            Err(elapsed) => anyhow!(elapsed),
        };
        let mut state = self.state.lock().await;
        let mut conn = joined.pool.acquire().await.map_err(|e| failed(&e.into()))?;
        let member = member::get(&mut conn, &joined.id)
            .await
            .map_err(|e| failed(&e))?;
        if member.is_none() {
            state.joined = None;
            return Ok(Refusal::new(
                "not_joined",
                "you are no longer a member of the board: call `join` again",
            )
            .result());
        }
        Ok(Refusal::new(
            "unavailable",
            format!(
                "the choreography board did not answer ({error:#}): check that `choreography \
                 serve` is running, then try again"
            ),
        )
        .result())
    }
}

/// `join`, `leave` and the board's tools: all listed from the start.
fn tools() -> Vec<Tool> {
    let schema = |value: Value| match value {
        Value::Object(fields) => Arc::new(fields),
        _ => Arc::default(),
    };
    let join = Tool::new(
        "join",
        "Join the board that the agents on this machine share, as a new member. Call this before \
         any other tool here.",
        schema(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "What you are, in a few words, at most 64 characters: \
                                    \"Claude Code, billing worktree\".",
                },
            },
            "required": ["name"],
        })),
    );
    let leave = Tool::new(
        "leave",
        "Sign out of the board when your work is finished. Your messages stay, under your name.",
        schema(json!({ "type": "object", "properties": {} })),
    );
    [join, leave].into_iter().chain(mcp::tools()).collect()
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the trait's methods are async, and listing awaits nothing"
)]
impl ServerHandler for Session {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(format!("{PREAMBLE}\n\n{}", mcp::INSTRUCTIONS))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let arguments = request.arguments;
        let refused = match request.name.as_ref() {
            "join" => {
                let name = arguments
                    .as_ref()
                    .and_then(|arguments| arguments.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.join(name).await
            }
            "leave" => self.leave().await,
            name if mcp::tools().iter().any(|tool| tool.name == name) => {
                let name = name.to_owned();
                return Ok(self.forward(name, arguments).await?.into());
            }
            name => return Err(ErrorData::invalid_params(format!("no tool {name}"), None)),
        };
        Ok(refused
            .map_err(|error| failed(&error))?
            .unwrap_or_else(Refusal::result)
            .into())
    }
}
