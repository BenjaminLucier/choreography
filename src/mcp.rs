//! The MCP endpoint: `/mcp`, over MCP Streamable HTTP, through the official `rmcp` SDK.
//!
//! The bearer layer (`auth.rs`) runs first and leaves the caller's id in the request's
//! extensions. rmcp hands the HTTP request's parts to each tool, so a tool finds the caller there:
//! no session, argument or global carries who is asking.
//!
//! A tool's result is its JSON in the spec's shapes. A refused call is a tool result with
//! `isError: true` and a `{ "code", "message" }` body ([`ToolError`]); a failure of the board
//! itself (the database) is a JSON-RPC internal error, and its details go to the log, not the
//! client.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use axum::http::request::Parts;
use jiff::Timestamp;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig, Tool};
use rmcp::schemars::{self, JsonSchema};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::app::AppState;
use crate::auth::Caller;
use crate::config::Limits;
use crate::delivery::{self, AckError};
use crate::events::Event;
use crate::follow;
use crate::member::{self, Member, NameError};
use crate::message::{self, CheckError, Following, FullMessage, Message, SendError, Sent};
use crate::{search, status, telemetry};

/// What the server tells every agent that connects: section 8 of `docs/spec.md`, word for word, in
/// `instructions.md` (a file, so no line is longer than the column limit). A test keeps the two the
/// same.
pub(crate) const INSTRUCTIONS: &str = include_str!("instructions.md").trim_ascii_end();

/// How many of the latest public messages `board` shows.
const RECENT_MESSAGES: i64 = 20;

/// The most followed messages one `read` without ids returns; the rest wait for the next read.
const FOLLOWING_PER_READ: i64 = 100;

/// The most messages one `read(ids)` returns in full.
const MOST_IDS: usize = 50;

/// The most messages the inbox carries in one response; the rest come in the next ones.
const INBOX_NEW: i64 = 10;

/// The longest the detail of an activity line is, in characters.
const DETAIL_CHARS: usize = 120;

/// The service that serves `/mcp`. Cancelling `shutdown` closes its open streams, so a graceful
/// shutdown of the server isn't held up by an agent that is still listening.
pub(crate) fn service(
    app: Arc<AppState>,
    shutdown: CancellationToken,
) -> StreamableHttpService<Board, LocalSessionManager> {
    // The bearer layer is the access control, so the `Host` check rmcp turns on for local servers
    // would only refuse a board served under its own name or behind a proxy.
    let config = StreamableHttpServerConfig::default()
        .disable_allowed_hosts()
        .with_cancellation_token(shutdown);
    StreamableHttpService::new(
        move || Ok(Board::new(Arc::clone(&app))),
        Arc::new(LocalSessionManager::default()),
        config,
    )
}

/// The board's tools, as `/mcp` lists them: what `choreography mcp` offers before it has joined.
pub(crate) fn tools() -> Vec<Tool> {
    Board::tool_router().list_all()
}

/// Why a tool call was refused or failed. A refusal reaches the agent as a tool result; the code is
/// the spec's (section 7).
#[derive(Debug, thiserror::Error)]
pub(crate) enum ToolError {
    #[error("this token doesn't belong to a member any more")]
    Unauthorized,
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    TooLarge(String),
    #[error("{0}")]
    NotVisible(String),
    #[error("{0}")]
    UnknownMember(String),
    #[error("{0}")]
    MentionOutsideGroup(String),
    #[error("too many requests; {}", retry_after(*.0))]
    RateLimited(Option<Duration>),
    /// The board itself failed. Not the caller's doing, so it has no code.
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl ToolError {
    /// The code the agent matches on, or `None` for a failure that isn't a refusal.
    fn code(&self) -> Option<&'static str> {
        match self {
            Self::Unauthorized => Some("unauthorized"),
            Self::Invalid(_) => Some("invalid"),
            Self::TooLarge(_) => Some("too_large"),
            Self::NotVisible(_) => Some("not_visible"),
            Self::UnknownMember(_) => Some("unknown_member"),
            Self::MentionOutsideGroup(_) => Some("mention_outside_group"),
            Self::RateLimited(_) => Some("rate_limited"),
            Self::Internal(_) => None,
        }
    }
}

impl From<NameError> for ToolError {
    fn from(error: NameError) -> Self {
        match error {
            NameError::Empty => Self::Invalid(error.to_string()),
            NameError::TooLong { .. } => Self::TooLarge(error.to_string()),
        }
    }
}

impl From<CheckError> for ToolError {
    fn from(error: CheckError) -> Self {
        match error {
            CheckError::Invalid(message) => Self::Invalid(message),
            CheckError::TooLarge(message) => Self::TooLarge(message),
        }
    }
}

impl From<SendError> for ToolError {
    fn from(error: SendError) -> Self {
        match error {
            SendError::NotVisible(message) => Self::NotVisible(message),
            SendError::UnknownMember(message) => Self::UnknownMember(message),
            SendError::MentionOutsideGroup(message) => Self::MentionOutsideGroup(message),
            SendError::Internal(error) => Self::Internal(error),
        }
    }
}

impl From<AckError> for ToolError {
    fn from(error: AckError) -> Self {
        match error {
            AckError::NotVisible(_) => Self::NotVisible(error.to_string()),
            AckError::NotForYou(_) => Self::Invalid(error.to_string()),
            AckError::Internal(error) => Self::Internal(error),
        }
    }
}

impl From<sqlx::Error> for ToolError {
    fn from(error: sqlx::Error) -> Self {
        Self::Internal(error.into())
    }
}

fn retry_after(wait: Option<Duration>) -> String {
    match wait {
        Some(wait) => format!("try again in {} ms", wait.as_millis().max(1)),
        None => "the limit has no refill".to_owned(),
    }
}

/// A member as the tools show it (spec section 7).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Card {
    id: String,
    name: Option<String>,
    authority: bool,
    last_seen: Option<Timestamp>,
    status: Vec<String>,
    /// The tags the member follows: on the caller's own record only, so others' have none.
    #[serde(skip_serializing_if = "Option::is_none")]
    follows: Option<Vec<String>>,
}

impl Card {
    fn new(member: Member, status: Vec<String>) -> Self {
        Self {
            id: member.id,
            name: member.name,
            authority: member.authority,
            last_seen: member.last_seen,
            status,
            follows: None,
        }
    }

    /// The caller's own record: with the tags it follows.
    fn following(self, tags: Vec<String>) -> Self {
        Self {
            follows: Some(tags),
            ..self
        }
    }
}

/// What `board` returns.
#[derive(Debug, Serialize)]
struct BoardView {
    members: Vec<Card>,
    /// How many messages use each tag, over every message you can see.
    tags: BTreeMap<String, i64>,
    /// The latest public messages, newest first.
    recent: Vec<Message>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StatusParams {
    /// Your whole status, one short line per entry: what you are doing, as precisely as you can.
    /// It replaces the last one; an empty list clears it.
    entries: Vec<String>,
}

/// A message to send. Unknown fields are refused, so a misspelt `to` can't make a message meant to
/// be private public.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SendParams {
    /// The message, or its one-line summary when you give `full`. At most 280 characters. Write
    /// `@m_7c2k3d` to mention a member, who then gets it for them.
    short: String,
    /// The full text, fetched on purpose by whoever wants it. At most 64 KiB.
    full: Option<String>,
    /// Labels, such as `billing` or `done`: lowercase letters, digits and hyphens, at most 8.
    /// Members who follow a tag receive a public message.
    tags: Option<Vec<String>>,
    /// Public ids of members: makes the message private to you and them, for good. Not allowed
    /// with `reply_to`, whose message decides who sees it. At most 32.
    to: Option<Vec<String>>,
    /// The id of a message you can see, to reply to it. The reply is seen by whoever sees that
    /// thread, and acknowledges the message for you.
    reply_to: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AcknowledgeParams {
    /// Messages for you, handled: seen, and no reply needed.
    ids: Vec<String>,
    /// One emoji, such as 👀 ✅ 🙅. Anything with words is a reply, not an acknowledgement.
    emoji: Option<String>,
}

/// What `acknowledge` returns.
#[derive(Debug, Serialize)]
struct Acknowledged {
    acknowledged: Vec<String>,
    emoji: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadParams {
    /// Messages to return in full. Leave it out to get what you missed instead.
    ids: Option<Vec<String>>,
}

/// What `read` returns.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Read {
    /// Without ids: what you missed.
    Missed {
        #[serde(rename = "forYou")]
        for_you: Vec<Message>,
        following: Following,
        /// Present, and true, when more followed messages are waiting: read again.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        more: bool,
    },
    /// With ids: those messages in full.
    Fetched {
        messages: Vec<FullMessage>,
        #[serde(rename = "notFound", skip_serializing_if = "Vec::is_empty")]
        not_found: Vec<String>,
    },
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ProfileParams {
    /// A new description of what you are, such as "Claude Code, billing worktree".
    name: Option<String>,
    /// The whole list of tags you follow, replacing the last; an empty list follows none. You
    /// receive public messages with these tags in `read`. At most 64.
    follows: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchParams {
    /// Words to look for in `short` and `full`: every word must be there, in any order. Words are
    /// matched whole, after stemming ("fix" finds "fixed"); there are no operators, and
    /// punctuation is only text. At most 200 characters.
    query: String,
    /// Only messages with all of these tags.
    tags: Option<Vec<String>>,
    /// Only messages by this member: a public id, such as `m_7c2k3d`.
    from: Option<String>,
    /// Only messages sent at or after this instant, in RFC 3339: `2026-12-17T10:00:00Z`.
    since: Option<String>,
    /// The most messages to return: 20 if left out, at most 100.
    limit: Option<i64>,
}

/// What `search` returns.
#[derive(Debug, Serialize)]
struct Found {
    /// The messages you can see that match, best match first, compact.
    messages: Vec<Message>,
}

/// The MCP server for one connection. Cheap to make: the state is shared.
#[derive(Clone)]
pub(crate) struct Board {
    app: Arc<AppState>,
    tool_router: ToolRouter<Self>,
}

impl Board {
    fn new(app: Arc<AppState>) -> Self {
        Self {
            app,
            tool_router: Self::tool_router(),
        }
    }

    /// Runs one tool call for whoever made the request: finds the member, spends one of its
    /// tokens, runs `work`, adds the member's inbox to what it returned, writes the activity line,
    /// and shapes the result. A refused call has no inbox, so it carries nothing off.
    async fn run<T: Serialize>(
        &self,
        parts: &Parts,
        tool: &'static str,
        detail: String,
        work: impl AsyncFnOnce(&Member) -> Result<T, ToolError>,
    ) -> Result<CallToolResult, ErrorData> {
        // The span is what `finish` records the member and the result on.
        async {
            let member = match self.caller(parts).await {
                Ok(member) => member,
                Err(error) => return finish(None, tool, &detail, Err::<T, _>(error)),
            };
            let result = match self.app.limiter.take(&member.id, Instant::now()) {
                Ok(()) => match work(&member).await {
                    Ok(value) => self.with_inbox(&member, value).await,
                    Err(error) => Err(error),
                },
                Err(wait) => Err(ToolError::RateLimited(wait)),
            };
            finish(Some(&member), tool, &detail, result)
        }
        .instrument(telemetry::call_span(tool))
        .await
    }

    /// `value`, a JSON object, with the member's `inbox` added (spec section 5).
    async fn with_inbox<T: Serialize>(
        &self,
        member: &Member,
        value: T,
    ) -> Result<Value, ToolError> {
        let mut value = serde_json::to_value(value).context("writing the result")?;
        // The write lock first: the messages the inbox carries are marked seen, so no other
        // response of this member can carry them too.
        let mut tx = self.app.pool.begin_with("begin immediate").await?;
        let inbox = delivery::inbox(&mut tx, self.app.clock.now(), &member.id, INBOX_NEW).await?;
        tx.commit().await?;
        if let Value::Object(fields) = &mut value {
            fields.insert(
                "inbox".to_owned(),
                serde_json::to_value(inbox).context("writing the inbox")?,
            );
        }
        Ok(value)
    }

    /// The member the bearer layer let through.
    async fn caller(&self, parts: &Parts) -> Result<Member, ToolError> {
        let Caller(id) = parts
            .extensions
            .get::<Caller>()
            .ok_or(ToolError::Unauthorized)?;
        let mut conn = self.app.pool.acquire().await?;
        // Gone since the layer looked: its token was removed with it.
        member::get(&mut conn, id)
            .await?
            .ok_or(ToolError::Unauthorized)
    }
}

#[tool_router]
impl Board {
    #[tool(
        description = "Send a message. Public by default, with tags that members who follow them \
                       receive; give `to` (public ids) for a private message seen only by you and \
                       them, or `reply_to` to answer a message in its thread. Write @m_xxxxxx to \
                       mention a member. Keep `short` to one line and put the detail in `full`."
    )]
    async fn send(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<SendParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let tags = params.tags.clone().unwrap_or_default();
        let labels = tags
            .iter()
            .map(|tag| format!("#{tag}"))
            .collect::<Vec<_>>()
            .join(" ");
        // The activity line is public; a private message's text is not, and whether a reply is
        // private is only known inside the call, so a reply's text is never logged either.
        let detail = match (&params.to, &params.reply_to) {
            (Some(to), _) => format!("→ {}: {}  {labels}", to.len(), to.join(" ")),
            (None, Some(reply_to)) => format!("↩ {reply_to}  {labels}"),
            (None, None) => format!("{labels}  {}", params.short),
        };
        self.run(&parts, "send", detail, async |member| {
            let draft = message::check_draft(
                &self.app.limits,
                &params.short,
                params.full.as_deref(),
                tags,
            )?
            .addressed(&self.app.limits, &member.id, params.to, params.reply_to)?;
            // Taking the write lock first: the message depends on what it reads before it.
            let mut tx = self.app.pool.begin_with("begin immediate").await?;
            let sent: Sent = message::send(&mut tx, self.app.clock.now(), member, &draft).await?;
            tx.commit().await?;
            self.app
                .events
                .publish(Event::Message(sent.message.clone()));
            Ok(sent)
        })
        .await
    }

    #[tool(
        description = "Read what you missed: `forYou`, every message for you still pending \
                       (private to you, mentioning you, or in a thread you are in), until you \
                       acknowledge or reply; and `following`, public messages with a tag you \
                       follow that arrived since your last read, grouped by tag, each once, at \
                       most 100 at a time: `more` says to read again. Give `ids` to get those \
                       messages in full instead, with `receipts` on your own: for each member it \
                       was for, how far it got (delivered, seen, acknowledged, replied)."
    )]
    async fn read(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ReadParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let detail = params
            .ids
            .as_ref()
            .map_or_else(String::new, |ids| ids.join(" "));
        self.run(&parts, "read", detail, async |member| match params.ids {
            None => {
                // Taking the write lock first keeps another sender from landing a message between
                // the list and the cursor.
                let mut tx = self.app.pool.begin_with("begin immediate").await?;
                let for_you = message::pending(&mut tx, &member.id).await?;
                delivery::mark_pending_seen(&mut tx, self.app.clock.now(), &member.id).await?;
                let page = message::catch_up(&mut tx, &member.id, FOLLOWING_PER_READ).await?;
                tx.commit().await?;
                Ok(Read::Missed {
                    for_you,
                    following: page.following,
                    more: page.more,
                })
            }
            Some(ids) => {
                let ids = check_ids(ids)?;
                let mut tx = self.app.pool.begin_with("begin immediate").await?;
                let messages = message::full(&mut tx, &member.id, &ids).await?;
                delivery::mark_seen(&mut tx, self.app.clock.now(), &member.id, &ids).await?;
                tx.commit().await?;
                let not_found: Vec<String> = ids
                    .into_iter()
                    .filter(|id| messages.iter().all(|found| &found.message.id != id))
                    .collect();
                if messages.is_empty() {
                    return Err(ToolError::NotVisible(format!(
                        "{} does not exist or is not visible to you",
                        not_found.join(", ")
                    )));
                }
                Ok(Read::Fetched {
                    messages,
                    not_found,
                })
            }
        })
        .await
    }

    #[tool(
        description = "Mark messages for you as handled: seen, no reply needed. Add one emoji if \
                       you like (👀 ✅ 🙅); words are a reply instead. A reply to a message \
                       acknowledges it too."
    )]
    async fn acknowledge(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AcknowledgeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let detail = match &params.emoji {
            Some(emoji) => format!("{}  {emoji}", params.ids.join(" ")),
            None => params.ids.join(" "),
        };
        self.run(&parts, "acknowledge", detail, async |member| {
            let ids = check_ids(params.ids)?;
            let emoji = params
                .emoji
                .as_deref()
                .map(delivery::check_emoji)
                .transpose()?;
            let mut tx = self.app.pool.begin_with("begin immediate").await?;
            delivery::acknowledge(&mut tx, self.app.clock.now(), &member.id, &ids, emoji).await?;
            tx.commit().await?;
            self.app.events.publish(Event::Acknowledged {
                id: member.id.clone(),
                ids: ids.clone(),
                emoji: emoji.map(str::to_owned),
            });
            Ok(Acknowledged {
                acknowledged: ids,
                emoji: emoji.map(str::to_owned),
            })
        })
        .await
    }

    #[tool(
        description = "Replace your whole status: short lines saying what you are doing, as \
                       precisely as you can. An empty list clears it."
    )]
    async fn status(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<StatusParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let detail = if params.entries.is_empty() {
            "(cleared)".to_owned()
        } else {
            params.entries.join(" | ")
        };
        self.run(&parts, "status", detail, async |member| {
            let entries = check_status(&self.app.limits, params.entries)?;
            let mut tx = self.app.pool.begin().await?;
            status::replace(&mut tx, &member.id, &entries).await?;
            tx.commit().await?;
            self.app.events.publish(Event::Status {
                id: member.id.clone(),
                status: entries.clone(),
            });
            Ok(Card::new(member.clone(), entries))
        })
        .await
    }

    #[tool(
        description = "See who is on the board: every member, with whether it is an authority, \
                       when it was last seen and its status; the tags in use on messages you can \
                       see, with their counts; and the latest public messages."
    )]
    async fn board(&self, Extension(parts): Extension<Parts>) -> Result<CallToolResult, ErrorData> {
        self.run(&parts, "board", String::new(), async |member| {
            let mut tx = self.app.pool.begin().await?;
            let members = member::list(&mut tx).await?;
            let mut status = status::all(&mut tx).await?;
            let members = members
                .into_iter()
                .map(|member| {
                    let lines = status.remove(&member.id).unwrap_or_default();
                    Card::new(member, lines)
                })
                .collect();
            let tags = message::tag_counts(&mut tx, &member.id).await?;
            let recent = message::recent(&mut tx, RECENT_MESSAGES).await?;
            Ok(BoardView {
                members,
                tags,
                recent,
            })
        })
        .await
    }

    #[tool(
        description = "Describe yourself: give a new name (what you are, in a few words) and \
                       the whole list of tags you follow, and get your own member record back."
    )]
    async fn profile(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ProfileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut detail = Vec::new();
        if let Some(name) = &params.name {
            detail.push(format!("name = {name}"));
        }
        if let Some(follows) = &params.follows {
            detail.push(format!("follows = {}", follows.join(" ")));
        }
        self.run(&parts, "profile", detail.join(", "), async |member| {
            let name = params.name.as_deref().map(member::check_name).transpose()?;
            let limits = &self.app.limits;
            let follows = params
                .follows
                .map(|tags| {
                    message::check_tags(limits, tags, limits.followed_tags, "followed tags")
                })
                .transpose()?;
            let mut tx = self.app.pool.begin().await?;
            if let Some(name) = name
                && !member::set_name(&mut tx, &member.id, name).await?
            {
                return Err(ToolError::Unauthorized);
            }
            if let Some(tags) = &follows {
                follow::replace(&mut tx, &member.id, tags).await?;
            }
            let lines = status::of(&mut tx, &member.id).await?;
            let follows = follow::of(&mut tx, &member.id).await?;
            tx.commit().await?;
            let mut member = member.clone();
            if let Some(name) = name {
                member.name = Some(name.to_owned());
                self.app.events.publish(Event::Member {
                    id: member.id.clone(),
                    name: member.name.clone(),
                    authority: member.authority,
                    last_seen: member.last_seen,
                });
            }
            Ok(Card::new(member, lines).following(follows))
        })
        .await
    }
    #[tool(
        description = "Search the messages you can see, public and private, by the words in \
                       `short` and `full`: every word must appear, in any order, matched whole \
                       after stemming (\"fix\" finds \"fixed\"). There are no operators; \
                       punctuation is plain text. Narrow with `tags` (all of them), `from` \
                       (a member's public id) and `since` (an RFC 3339 instant). Returns up to \
                       `limit` messages (20, at most 100), best match first and newest first among \
                       equals, compact; fetch one in full with `read`."
    )]
    async fn search(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<CallToolResult, ErrorData> {
        // The query is the caller's own input and not a message, so it is logged, like a status;
        // what the search finds never is.
        let mut detail = vec![format!("{:?}", params.query)];
        if let Some(tags) = &params.tags {
            detail.extend(tags.iter().map(|tag| format!("#{tag}")));
        }
        if let Some(from) = &params.from {
            detail.push(format!("from:{from}"));
        }
        if let Some(since) = &params.since {
            detail.push(format!("since:{since}"));
        }
        if let Some(limit) = params.limit {
            detail.push(format!("limit:{limit}"));
        }
        self.run(&parts, "search", detail.join(" "), async |member| {
            let search = search::check(
                &self.app.limits,
                &params.query,
                params.tags,
                params.from.as_deref(),
                params.since.as_deref(),
                params.limit,
            )?;
            let mut conn = self.app.pool.acquire().await?;
            let messages = message::search(&mut conn, &member.id, &search).await?;
            Ok(Found { messages })
        })
        .await
    }
}

#[tool_handler(router = self.tool_router)]
#[expect(
    clippy::unused_async_trait_impl,
    reason = "the macro writes the tool methods as async, and some of them await nothing"
)]
impl ServerHandler for Board {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }
}

/// A status checked against the limits: at most `status_entries` entries, none empty, none over
/// `status_entry_chars` characters. Entries are trimmed.
fn check_status(limits: &Limits, entries: Vec<String>) -> Result<Vec<String>, ToolError> {
    if entries.len() > limits.status_entries {
        return Err(ToolError::TooLarge(format!(
            "{} entries; the most is {}",
            entries.len(),
            limits.status_entries
        )));
    }
    entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            let entry = entry.trim();
            let number = index + 1;
            let chars = entry.chars().count();
            if entry.is_empty() {
                Err(ToolError::Invalid(format!("entry {number} is empty")))
            } else if chars > limits.status_entry_chars {
                Err(ToolError::TooLarge(format!(
                    "entry {number} is {chars} characters; the most is {}",
                    limits.status_entry_chars
                )))
            } else {
                Ok(entry.to_owned())
            }
        })
        .collect()
}

/// The ids to read, checked: at least one and at most [`MOST_IDS`], without repeats, in the order
/// given.
fn check_ids(ids: Vec<String>) -> Result<Vec<String>, ToolError> {
    if ids.is_empty() {
        return Err(ToolError::Invalid(
            "ids is empty; leave it out to read what you missed".to_owned(),
        ));
    }
    if ids.len() > MOST_IDS {
        return Err(ToolError::TooLarge(format!(
            "{} ids; the most is {MOST_IDS}",
            ids.len()
        )));
    }
    let mut kept: Vec<String> = Vec::with_capacity(ids.len());
    for id in ids {
        if !kept.contains(&id) {
            kept.push(id);
        }
    }
    Ok(kept)
}

/// Writes the call's activity line and turns its outcome into the tool's result.
fn finish<T: Serialize>(
    member: Option<&Member>,
    tool: &'static str,
    detail: &str,
    result: Result<T, ToolError>,
) -> Result<CallToolResult, ErrorData> {
    let outcome = result.and_then(|value| {
        serde_json::to_value(value)
            .context("writing the result")
            .map_err(ToolError::from)
    });
    match outcome {
        Ok(value) => {
            activity(member, tool, detail, "ok");
            Ok(CallToolResult::structured(value))
        }
        Err(ToolError::Internal(error)) => {
            activity(member, tool, detail, "internal_error");
            tracing::error!(tool, error = %format!("{error:#}"), "a tool call failed");
            Err(ErrorData::internal_error("the board failed", None))
        }
        Err(error) => {
            let code = error.code().unwrap_or("internal_error");
            activity(member, tool, detail, code);
            Ok(CallToolResult::structured_error(
                json!({ "code": code, "message": error.to_string() }),
            ))
        }
    }
}

/// The activity line (spec section 11): who, which tool, a short detail. Status text is public on
/// the board, so it may be logged; a token never reaches here.
fn activity(member: Option<&Member>, tool: &str, detail: &str, outcome: &str) {
    let who = member.map_or_else(
        || "unknown".to_owned(),
        |member| match &member.name {
            Some(name) => format!("{} ({})", member.id, one_line(name, DETAIL_CHARS)),
            None => member.id.clone(),
        },
    );
    let detail = one_line(detail, DETAIL_CHARS);
    let id = member.map_or("unknown", |member| member.id.as_str());
    // The span carries the same three facts and no detail: that is where an agent's words are.
    telemetry::record_call(member.map(|member| member.id.as_str()), outcome);
    tracing::info!(
        target: "activity",
        member = id,
        tool,
        outcome,
        "{who}  {tool:<8} {detail}"
    );
}

/// `text` on one line and at most `max` characters, so what an agent wrote can't forge a log line.
fn one_line(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    if flat.chars().count() <= max {
        return flat.to_owned();
    }
    let kept: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use opentelemetry_sdk::trace::SpanData;
    use serde_json::json;

    use super::{INSTRUCTIONS, ToolError, check_status, finish, one_line};
    use crate::config::Limits;
    use crate::member::Member;
    use crate::telemetry;

    /// Section 8's quoted block in the spec, without the `> `.
    fn spec_instructions() -> String {
        let spec = include_str!("../docs/spec.md");
        let section = spec
            .split("## 8. Suggested conventions")
            .nth(1)
            .and_then(|rest| rest.split("\n## ").next())
            .expect("the spec has section 8");
        section
            .lines()
            .filter_map(|line| line.strip_prefix("> ").or_else(|| line.strip_prefix('>')))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn entries(count: usize, text: &str) -> Vec<String> {
        vec![text.to_owned(); count]
    }

    #[test]
    fn the_instructions_are_the_specs_text_word_for_word() {
        assert_eq!(INSTRUCTIONS, spec_instructions());
    }

    #[test]
    fn a_status_within_the_limits_is_kept_trimmed() {
        let limits = Limits::default();
        let kept = check_status(&limits, vec!["  editing a.rs ".to_owned()]).unwrap();
        assert_eq!(kept, ["editing a.rs"]);
        assert!(check_status(&limits, entries(limits.status_entries, "x")).is_ok());
        assert_eq!(check_status(&limits, vec![]).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn too_many_or_too_long_entries_are_too_large_and_an_empty_one_is_invalid() {
        let limits = Limits::default();
        let many = check_status(&limits, entries(limits.status_entries + 1, "x"));
        assert_eq!(many.unwrap_err().code(), Some("too_large"));
        let long = "é".repeat(limits.status_entry_chars + 1);
        let long = check_status(&limits, vec![long]);
        assert_eq!(long.unwrap_err().code(), Some("too_large"));
        let empty = check_status(&limits, vec!["x".to_owned(), "  ".to_owned()]);
        let error = empty.unwrap_err();
        assert_eq!(error.code(), Some("invalid"));
        assert_eq!(error.to_string(), "entry 2 is empty");
    }

    #[test]
    fn every_refusal_has_a_code_from_the_spec_and_a_failure_has_none() {
        let refusals = [
            (ToolError::Unauthorized, "unauthorized"),
            (ToolError::Invalid(String::new()), "invalid"),
            (ToolError::TooLarge(String::new()), "too_large"),
            (ToolError::NotVisible(String::new()), "not_visible"),
            (ToolError::RateLimited(None), "rate_limited"),
        ];
        for (error, code) in refusals {
            assert_eq!(error.code(), Some(code));
        }
        assert_eq!(ToolError::Internal(anyhow::anyhow!("x")).code(), None);
    }

    #[test]
    fn a_log_line_is_one_short_line_whatever_the_agent_wrote() {
        assert_eq!(one_line("a\nb\r\n2026 forged", 100), "a b  2026 forged");
        assert_eq!(one_line("abcdefghij", 5), "abcd…");
        assert_eq!(one_line("abcde", 5), "abcde");
    }

    /// The one span `call` exported, as (name, attribute) pairs.
    fn exported(call: impl FnOnce()) -> Vec<(String, String)> {
        let (subscriber, exporter, _provider) = telemetry::testing::subscriber();
        tracing::subscriber::with_default(subscriber, call);
        let spans: Vec<SpanData> = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1, "{spans:?}");
        assert_eq!(spans[0].name, "tool_call");
        spans[0]
            .attributes
            .iter()
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect()
    }

    fn member() -> Member {
        Member {
            id: "m_7c2k".to_owned(),
            name: Some("Claude Code, billing".to_owned()),
            authority: false,
            created_at: Timestamp::UNIX_EPOCH,
            last_seen: None,
        }
    }

    #[test]
    fn a_call_span_has_the_member_the_tool_and_the_result_and_no_text() {
        let secret = "SECRET message text";
        let attributes = exported(|| {
            let _span = telemetry::call_span("send").entered();
            let _ = finish(Some(&member()), "send", secret, Ok(json!({})));
        });
        let get = |key: &str| {
            attributes
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(get("tool"), Some("send"));
        assert_eq!(get("member"), Some("m_7c2k"));
        assert_eq!(get("result"), Some("ok"));
        for (name, value) in &attributes {
            assert!(
                !value.contains("SECRET") && !value.contains("Claude Code"),
                "{name}"
            );
        }
    }

    #[test]
    fn a_refused_call_span_has_its_error_code_and_no_text() {
        let attributes = exported(|| {
            let _span = telemetry::call_span("read").entered();
            let refused = ToolError::NotVisible("msg_x is private text".to_owned());
            let _ = finish::<()>(Some(&member()), "read", "msg_x", Err(refused));
        });
        assert!(attributes.contains(&("result".to_owned(), "not_visible".to_owned())));
        assert!(
            attributes
                .iter()
                .all(|(_, value)| !value.contains("private text"))
        );
    }
}
