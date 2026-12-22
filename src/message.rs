//! Messages: what members say on the board. The shapes the tools return, the checks on what a
//! member sends, and the repository.
//!
//! A message is public, or private to a group (`group.rs`), and a reply has its root's visibility.
//! Which messages a member can see is written once, in the `message_visible` view
//! (`migrations/0005_private_groups_and_threads.sql`): a list or lookup that shows a member
//! messages joins it on the member's id and the message's `seq`. Lists of public messages (what
//! `board` shows as recent, what a member follows) filter on `group_id is null` instead, which
//! never shows a private message to anyone. `search` joins it too.
//!
//! A message is ordered by its `seq`, which increases with every insert and is never reused, not
//! by the time it was sent: two messages sent in the same millisecond have the same `sent_at`
//! text, and the following cursor is a `seq`.
//!
//! Repositories run on the connection or transaction they are given and never read the clock; the
//! caller says what time it is.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result};
use jiff::Timestamp;
use jiff_sqlx::ToSqlx;
use serde::Serialize;
use sqlx::SqliteConnection;

use crate::config::Limits;
use crate::credential;
use crate::delivery::{self, Receipt};
use crate::follow;
use crate::group;
use crate::member::Member;
use crate::mention;
use crate::search::Search;

/// How many times a new message is tried with a fresh id before giving up; see `member::add`.
const ATTEMPTS: usize = 8;

/// Who wrote a message. `name` is the author's current name, or `null` when it has none or has
/// been removed from the board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Author {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
}

/// A message in its compact form (spec section 7): what an agent receives without asking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub(crate) struct Message {
    pub(crate) id: String,
    pub(crate) from: Author,
    pub(crate) short: String,
    /// In alphabetical order.
    pub(crate) tags: Vec<String>,
    /// `null` for a public message; for a private one, the other members of its group (a reply
    /// lists the group without the reply's own author), sorted.
    pub(crate) to: Option<Vec<String>>,
    /// The message this one replies to.
    pub(crate) reply_to: Option<String>,
    /// The root's id: the message's own id when it is a root.
    pub(crate) thread: String,
    #[cfg_attr(test, ts(type = "string"))]
    pub(crate) sent_at: Timestamp,
    /// The length of `full` in characters, present only when there is a `full`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) full_chars: Option<u64>,
}

/// A message in its full form, from `read(ids)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct FullMessage {
    #[serde(flatten)]
    pub(crate) message: Message,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) full: Option<String>,
    /// The members the message mentions, in the order of their ids; a removed member has no name.
    pub(crate) mentions: Vec<Author>,
    /// How far the message got with each member it was for, only on the caller's own messages
    /// (spec section 5); `None`, and absent, on anyone else's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) receipts: Option<Vec<Receipt>>,
}

/// What `send` returns: the stored message, and the mentions that named nobody.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Sent {
    #[serde(flatten)]
    pub(crate) message: Message,
    /// Ids written as `@m_…` that no member has, sorted. Left out when there are none.
    #[serde(rename = "unknownMentions", skip_serializing_if = "Vec::is_empty")]
    pub(crate) unknown_mentions: Vec<String>,
}

/// Why what a member sent was refused.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CheckError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    TooLarge(String),
}

/// A message that passed [`check_draft`], ready to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Draft {
    short: String,
    full: Option<String>,
    tags: Vec<String>,
    /// The ids mentioned in `short` and `full`, sorted.
    mentions: Vec<String>,
    /// Who a private message is for: not the author, no repeats, sorted. `None` is public.
    to: Option<Vec<String>>,
    /// The message this one answers.
    reply_to: Option<String>,
}

impl Draft {
    /// Whom the message is addressed to and what it answers, checked: a reply can't set `to`, `to`
    /// is not empty (leaving it out is how a message is made public, and an empty list must not
    /// do that by accident), doesn't hold the author, and has at most `recipients` members.
    pub(crate) fn addressed(
        self,
        limits: &Limits,
        author_id: &str,
        to: Option<Vec<String>>,
        reply_to: Option<String>,
    ) -> Result<Self, CheckError> {
        let to = match to {
            None => None,
            Some(_) if reply_to.is_some() => {
                return Err(CheckError::Invalid(
                    "a reply can't set to: it is seen by whoever sees the message it answers"
                        .to_owned(),
                ));
            }
            Some(to) if to.is_empty() => {
                return Err(CheckError::Invalid(
                    "to is empty; leave it out to send a public message".to_owned(),
                ));
            }
            Some(to) => {
                let to: BTreeSet<String> = to.into_iter().collect();
                if to.contains(author_id) {
                    return Err(CheckError::Invalid(
                        "to holds your own id; list the others only".to_owned(),
                    ));
                }
                if to.len() > limits.recipients {
                    return Err(CheckError::TooLarge(format!(
                        "{} recipients; the most is {}",
                        to.len(),
                        limits.recipients
                    )));
                }
                Some(to.into_iter().collect())
            }
        };
        Ok(Self {
            to,
            reply_to,
            ..self
        })
    }
}

/// What a member sent, checked against the limits: `short` not empty and at most `short_chars`
/// characters, `full` (if any) not empty and at most `full_bytes` bytes, and the tags valid (see
/// [`check_tags`]) and at most `tags_per_message`. Texts are trimmed.
pub(crate) fn check_draft(
    limits: &Limits,
    short: &str,
    full: Option<&str>,
    tags: Vec<String>,
) -> Result<Draft, CheckError> {
    let short = short.trim();
    let chars = short.chars().count();
    if short.is_empty() {
        return Err(CheckError::Invalid("short can't be empty".to_owned()));
    }
    if chars > limits.short_chars {
        return Err(CheckError::TooLarge(format!(
            "short is {chars} characters; the most is {}. Put the detail in full",
            limits.short_chars
        )));
    }
    let full = full.map(str::trim);
    if let Some(full) = full {
        if full.is_empty() {
            return Err(CheckError::Invalid(
                "full can't be empty; leave it out instead".to_owned(),
            ));
        }
        if full.len() > limits.full_bytes {
            return Err(CheckError::TooLarge(format!(
                "full is {} bytes; the most is {}",
                full.len(),
                limits.full_bytes
            )));
        }
    }
    let tags = check_tags(limits, tags, limits.tags_per_message, "tags")?;
    let mut mentions = mention::parse(short);
    if let Some(full) = full {
        mentions.extend(mention::parse(full));
    }
    Ok(Draft {
        short: short.to_owned(),
        full: full.map(str::to_owned),
        tags,
        mentions: mentions.into_iter().collect(),
        to: None,
        reply_to: None,
    })
}

/// Tags checked: each at most `tag_chars` characters and shaped `[a-z0-9][a-z0-9-]*`, then
/// de-duplicated, sorted, and at most `most` of them. `what` names the list in the message.
pub(crate) fn check_tags(
    limits: &Limits,
    tags: Vec<String>,
    most: usize,
    what: &str,
) -> Result<Vec<String>, CheckError> {
    for tag in &tags {
        let chars = tag.chars().count();
        if chars > limits.tag_chars {
            return Err(CheckError::TooLarge(format!(
                "the tag {tag:?} is {chars} characters; the most is {}",
                limits.tag_chars
            )));
        }
        if !is_tag(tag) {
            return Err(CheckError::Invalid(format!(
                "the tag {tag:?} isn't a tag: use lowercase letters, digits and hyphens, \
                 starting with a letter or digit"
            )));
        }
    }
    let tags: Vec<String> = tags
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if tags.len() > most {
        return Err(CheckError::TooLarge(format!(
            "{} {what}; the most is {most}",
            tags.len()
        )));
    }
    Ok(tags)
}

/// Whether `tag` is shaped `[a-z0-9][a-z0-9-]*`.
fn is_tag(tag: &str) -> bool {
    let mut bytes = tag.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// One message as the queries read it, before its tags are parsed.
struct Row {
    seq: i64,
    id: String,
    author_id: String,
    author_name: Option<String>,
    short: String,
    full_chars: Option<i64>,
    sent_at: jiff_sqlx::Timestamp,
    /// A JSON array of the message's tags, in no set order.
    tags: String,
    reply_to_id: Option<String>,
    thread_id: String,
    /// A JSON array of the other members of the message's private group; `None` when it is public.
    to_json: Option<String>,
}

impl Row {
    fn into_message(self) -> Result<Message> {
        let mut tags: Vec<String> =
            serde_json::from_str(&self.tags).context("reading a message's tags")?;
        tags.sort();
        let to = self
            .to_json
            .map(|json| serde_json::from_str::<Vec<String>>(&json))
            .transpose()
            .context("reading a message's recipients")?
            .map(|mut to| {
                to.sort();
                to
            });
        Ok(Message {
            thread: self.thread_id,
            id: self.id,
            from: Author {
                id: self.author_id,
                name: self.author_name,
            },
            short: self.short,
            tags,
            to,
            reply_to: self.reply_to_id,
            sent_at: self.sent_at.into(),
            full_chars: self
                .full_chars
                .map(u64::try_from)
                .transpose()
                .context("reading a message's length")?,
        })
    }
}

/// Why a message wasn't sent.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SendError {
    /// What it replies to doesn't exist or isn't visible to the author.
    #[error("{0}")]
    NotVisible(String),
    /// A recipient isn't a member.
    #[error("{0}")]
    UnknownMember(String),
    /// A private message mentions a member outside its group.
    #[error("{0}")]
    MentionOutsideGroup(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

/// A message a member can see, found by its id: what a reply to it inherits.
struct Target {
    id: String,
    thread_id: String,
    group_id: Option<i64>,
}

/// The message with this id, when `member_id` can see it.
async fn find_visible(
    conn: &mut SqliteConnection,
    member_id: &str,
    id: &str,
) -> Result<Option<Target>> {
    let row = sqlx::query!(
        r#"select m."id", m."thread_id", m."group_id"
           from "message" m
           join "message_visible" v on v."message_seq" = m."seq" and v."member_id" = $1
           where m."id" = $2"#,
        member_id,
        id
    )
    .fetch_optional(conn)
    .await
    .context("looking for the message")?;
    Ok(row.map(|row| Target {
        id: row.id,
        thread_id: row.thread_id,
        group_id: row.group_id,
    }))
}

/// Which of `ids` belong to a member, sorted.
async fn existing_members(conn: &mut SqliteConnection, ids: &[String]) -> Result<Vec<String>> {
    let ids_json = serde_json::to_string(ids).context("writing the ids")?;
    sqlx::query_scalar!(
        r#"select "id" from "member" where "id" in (select "value" from json_each($1))
           order by "id""#,
        ids_json
    )
    .fetch_all(conn)
    .await
    .context("looking for the members")
}

/// Who has written in the thread with this root id, the root's author included.
async fn thread_authors(conn: &mut SqliteConnection, thread_id: &str) -> Result<Vec<String>> {
    sqlx::query_scalar!(
        r#"select distinct "author_id" from "message" where "thread_id" = $1"#,
        thread_id
    )
    .fetch_all(conn)
    .await
    .context("reading who is in the thread")
}

/// A private group: its id and its members, sorted.
struct Group {
    id: i64,
    members: Vec<String>,
}

/// Stores a message from `author` and returns it, with the mentions that named no member. Run it
/// in a transaction that took the write lock first (`begin immediate`): it reads what the message
/// depends on, then writes the message, its tags and mentions, and who it is for.
///
/// - A reply takes its root's thread and private group; it must be to a message the author can
///   see. It acknowledges what it answers for the author.
/// - Otherwise a `to` makes a private group of the author and the recipients, who must all be
///   members.
/// - A mention of a member who is not in the private group is refused. A mention of nobody is only
///   reported back.
/// - The message is for a member (`delivery`) when the member is in its private group, is
///   mentioned, or has written in its thread, and never for the author.
pub(crate) async fn send(
    conn: &mut SqliteConnection,
    now: Timestamp,
    author: &Member,
    draft: &Draft,
) -> Result<Sent, SendError> {
    let target = match &draft.reply_to {
        Some(id) => Some(find_visible(conn, &author.id, id).await?.ok_or_else(|| {
            SendError::NotVisible(format!("{id} does not exist or is not visible to you"))
        })?),
        None => None,
    };
    let group = match (&target, &draft.to) {
        (Some(target), _) => match target.group_id {
            Some(id) => Some(Group {
                id,
                members: group::members(conn, id).await?,
            }),
            None => None,
        },
        (None, Some(to)) => Some(private_group(conn, author, to).await?),
        (None, None) => None,
    };
    let (mentioned, unknown_mentions) =
        resolve_mentions(conn, author, draft, group.as_ref()).await?;

    let full_chars = draft
        .full
        .as_ref()
        .map(|full| i64::try_from(full.chars().count()))
        .transpose()
        .context("counting the full text")?;
    for _ in 0..ATTEMPTS {
        let id = credential::new_message_id()?;
        let thread_id = target
            .as_ref()
            .map_or_else(|| id.clone(), |target| target.thread_id.clone());
        let reply_to_id = target.as_ref().map(|target| target.id.clone());
        let group_id = group.as_ref().map(|group| group.id);
        let inserted = sqlx::query_scalar!(
            r#"insert into "message" ("id", "author_id", "short", "full", "full_chars", "sent_at",
                                      "reply_to_id", "thread_id", "group_id")
               values ($1, $2, $3, $4, $5, $6, $7, $8, $9)
               returning "seq""#,
            id,
            author.id,
            draft.short,
            draft.full,
            full_chars,
            now.to_sqlx(),
            reply_to_id,
            thread_id,
            group_id,
        )
        .fetch_one(&mut *conn)
        .await;
        match inserted {
            Ok(seq) => {
                save_details(conn, seq, draft, &mentioned).await?;
                let audience = Audience {
                    mentioned: &mentioned,
                    group: group.as_ref(),
                    answered: reply_to_id.as_deref(),
                    thread_id: &thread_id,
                };
                make_for_you(conn, now, author, seq, &audience).await?;
                let to = group.map(|group| {
                    group
                        .members
                        .into_iter()
                        .filter(|member| *member != author.id)
                        .collect()
                });
                let message = Message {
                    thread: thread_id,
                    id,
                    from: Author {
                        id: author.id.clone(),
                        name: author.name.clone(),
                    },
                    short: draft.short.clone(),
                    tags: draft.tags.clone(),
                    to,
                    reply_to: reply_to_id,
                    sent_at: now,
                    full_chars: full_chars
                        .map(u64::try_from)
                        .transpose()
                        .map_err(anyhow::Error::from)?,
                };
                return Ok(Sent {
                    message,
                    unknown_mentions,
                });
            }
            Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {}
            Err(error) => {
                return Err(anyhow::Error::from(error)
                    .context("saving the message")
                    .into());
            }
        }
    }
    Err(anyhow::anyhow!("couldn't find an unused message id after {ATTEMPTS} tries").into())
}

/// Who a new message is for, besides its author.
struct Audience<'a> {
    mentioned: &'a [String],
    group: Option<&'a Group>,
    /// The id of the message it replies to.
    answered: Option<&'a str>,
    thread_id: &'a str,
}

/// Makes message `seq` pending for the members in its private group, those it mentions and, for a
/// reply, those who have written in its thread; and a reply acknowledges what it answers.
async fn make_for_you(
    conn: &mut SqliteConnection,
    now: Timestamp,
    author: &Member,
    seq: i64,
    audience: &Audience<'_>,
) -> Result<()> {
    let mut for_you: BTreeSet<String> = audience.mentioned.iter().cloned().collect();
    if let Some(group) = audience.group {
        for_you.extend(group.members.iter().cloned());
    }
    if audience.answered.is_some() {
        for_you.extend(thread_authors(conn, audience.thread_id).await?);
    }
    for_you.remove(&author.id);
    crate::delivery::create(conn, seq, &for_you).await?;
    if let Some(answered) = audience.answered {
        crate::delivery::acknowledge_reply(conn, now, &author.id, answered).await?;
    }
    Ok(())
}

/// The private group of `author` and the members in `to`, made when there is none yet. Every
/// recipient must be a member.
async fn private_group(
    conn: &mut SqliteConnection,
    author: &Member,
    to: &[String],
) -> Result<Group, SendError> {
    let known = existing_members(conn, to).await?;
    let unknown: Vec<&str> = to
        .iter()
        .filter(|id| !known.contains(id))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(SendError::UnknownMember(format!(
            "no member has the id {}",
            unknown.join(", ")
        )));
    }
    let mut members = to.to_vec();
    members.push(author.id.clone());
    members.sort();
    let id = group::find_or_create(conn, &members).await?;
    Ok(Group { id, members })
}

/// The members `draft` mentions (other than its author), and the ids that name nobody. In a
/// private group every member mentioned must be in it: a mention can't widen it.
async fn resolve_mentions(
    conn: &mut SqliteConnection,
    author: &Member,
    draft: &Draft,
    group: Option<&Group>,
) -> Result<(Vec<String>, Vec<String>), SendError> {
    let named: Vec<String> = draft
        .mentions
        .iter()
        .filter(|id| **id != author.id)
        .cloned()
        .collect();
    let members = existing_members(conn, &named).await?;
    let unknown = named
        .into_iter()
        .filter(|id| !members.contains(id))
        .collect();
    if let Some(group) = group {
        let outside: Vec<&str> = members
            .iter()
            .filter(|id| !group.members.contains(id))
            .map(String::as_str)
            .collect();
        if !outside.is_empty() {
            return Err(SendError::MentionOutsideGroup(format!(
                "{} is not in this private message's group, so it can't be mentioned; \
                 a private message can't be widened",
                outside.join(", ")
            )));
        }
    }
    Ok((members, unknown))
}

/// Saves a new message's tags and the members it mentions.
async fn save_details(
    conn: &mut SqliteConnection,
    seq: i64,
    draft: &Draft,
    mentioned: &[String],
) -> Result<()> {
    for tag in &draft.tags {
        sqlx::query!(
            r#"insert into "message_tag" ("message_seq", "tag") values ($1, $2)"#,
            seq,
            tag
        )
        .execute(&mut *conn)
        .await
        .context("saving a tag")?;
    }
    for member in mentioned {
        sqlx::query!(
            r#"insert into "message_mention" ("message_seq", "member_id") values ($1, $2)"#,
            seq,
            member
        )
        .execute(&mut *conn)
        .await
        .context("saving a mention")?;
    }
    Ok(())
}

/// The most recent public messages, newest first, at most `limit`.
pub(crate) async fn recent(conn: &mut SqliteConnection, limit: i64) -> Result<Vec<Message>> {
    sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id", null as "to_json?: String"
           from "message" m left join "member_name" a on a."id" = m."author_id"
           where m."group_id" is null
           order by m."seq" desc limit $1"#,
        limit
    )
    .fetch_all(conn)
    .await
    .context("reading the recent messages")?
    .into_iter()
    .map(Row::into_message)
    .collect()
}

/// The latest messages of every kind, private groups included, newest first, at most `limit`: what
/// the operator console shows (spec section 4). A private message lists the members of its
/// group other than its author, as everywhere.
#[cfg(feature = "web")]
pub(crate) async fn everything(conn: &mut SqliteConnection, limit: i64) -> Result<Vec<Message>> {
    sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  case when m."group_id" is not null then
                      (select json_group_array(g."member_id") from "private_group_member" g
                       where g."group_id" = m."group_id" and g."member_id" <> m."author_id")
                  end as "to_json?: String"
           from "message" m left join "member_name" a on a."id" = m."author_id"
           order by m."seq" desc limit $1"#,
        limit
    )
    .fetch_all(conn)
    .await
    .context("reading the latest messages")?
    .into_iter()
    .map(Row::into_message)
    .collect()
}

/// What the operator console's message list asks for; every part is optional and they combine
/// with "and".
#[cfg(feature = "web")]
#[derive(Debug, Default, Clone)]
pub(crate) struct Filter {
    /// Only messages carrying this tag.
    pub(crate) tag: Option<String>,
    /// Only messages by this member's public id.
    pub(crate) from: Option<String>,
    /// `Some(true)` only private messages, `Some(false)` only public ones.
    pub(crate) private: Option<bool>,
    /// `Some(true)` only messages still pending for at least one member, `Some(false)` only those
    /// pending for nobody.
    pub(crate) pending: Option<bool>,
    /// An FTS5 `MATCH` expression (`search::match_expression`).
    pub(crate) expression: Option<String>,
}

/// One page of the operator console's message list: the messages of any kind, private groups
/// included, that pass `filter`, newest first by `seq` (never by time, and never by rank, so a
/// search pages like the feed), with `seq` below `before` when given. Returns each message with
/// its `seq`, at most `limit`, plus whether more follow.
///
/// A message sent while a walk is under way has a higher `seq` than any cursor handed out, so it
/// can't shift a page: nothing is missed or repeated.
#[cfg(feature = "web")]
pub(crate) async fn page(
    conn: &mut SqliteConnection,
    filter: &Filter,
    before: Option<i64>,
    limit: i64,
) -> Result<(Vec<(i64, Message)>, bool)> {
    let rows = sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  case when m."group_id" is not null then
                      (select json_group_array(g."member_id") from "private_group_member" g
                       where g."group_id" = m."group_id" and g."member_id" <> m."author_id")
                  end as "to_json?: String"
           from "message" m left join "member_name" a on a."id" = m."author_id"
           where ($1 is null or m."seq" < $1)
             and ($2 is null or exists (select 1 from "message_tag" t
                                        where t."message_seq" = m."seq" and t."tag" = $2))
             and ($3 is null or m."author_id" = $3)
             and ($4 is null or (m."group_id" is not null) = $4)
             and ($5 is null or exists (select 1 from "delivery" d
                                        where d."message_seq" = m."seq"
                                          and d."acknowledged_at" is null) = $5)
             and ($6 is null or m."seq" in (select s."rowid" from "message_search" s
                                            where s."message_search" match $6))
           order by m."seq" desc limit $7"#,
        before,
        filter.tag,
        filter.from,
        filter.private,
        filter.pending,
        filter.expression,
        limit + 1
    )
    .fetch_all(conn)
    .await
    .context("reading a page of messages")?;
    let more = i64::try_from(rows.len()).is_ok_and(|n| n > limit);
    let kept = usize::try_from(limit).context("the page size")?;
    let page = rows
        .into_iter()
        .take(kept)
        .map(|row| {
            let seq = row.seq;
            row.into_message().map(|message| (seq, message))
        })
        .collect::<Result<_>>()?;
    Ok((page, more))
}

/// A thread as the operator console lists it: where it began, where it stands, and who is in it.
#[cfg(feature = "web")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ThreadHead {
    /// The `seq` of the thread's latest message: what the list orders by and a cursor stops at.
    pub(crate) seq: i64,
    /// The first message still stored: the root, unless retention removed it.
    pub(crate) first: Message,
    pub(crate) latest: Message,
    /// How many messages the thread holds.
    pub(crate) messages: i64,
    /// How many of them are still pending for at least one member.
    pub(crate) pending: i64,
    /// Everyone who wrote in it, in the order they first did.
    pub(crate) participants: Vec<Author>,
    /// Every tag any of its messages carries, sorted.
    pub(crate) tags: Vec<String>,
}

/// One author of a thread, as the database reports it.
#[cfg(feature = "web")]
#[derive(serde::Deserialize)]
struct Participant {
    id: String,
    name: Option<String>,
    seq: i64,
}

/// One page of the operator console's thread list: the threads, private groups included, in which
/// at least one message passes `filter` (the thread is shown whole, not just that message),
/// ordered by their latest message, newest first, by `seq` (never by time). Only threads whose
/// latest message has a `seq` below `before` when given. At most `limit`, plus whether more follow.
///
/// A message sent while a walk is under way gives its thread a `seq` above any cursor handed out,
/// so it can't shift a page, though a thread that moved up past the cursor is not seen again.
#[cfg(feature = "web")]
pub(crate) async fn thread_page(
    conn: &mut SqliteConnection,
    filter: &Filter,
    before: Option<i64>,
    limit: i64,
) -> Result<(Vec<ThreadHead>, bool)> {
    let rows = sqlx::query!(
        r#"select t."thread_id" as "thread_id!", t."first_seq" as "first_seq!: i64",
                  t."last_seq" as "last_seq!: i64", t."messages" as "messages!: i64",
                  (select json_group_array(json_object('id', x."author_id", 'name', mem."name",
                                                       'seq', x."first"))
                   from (select "author_id", min("seq") as "first" from "message"
                         where "thread_id" = t."thread_id" group by "author_id") x
                   left join "member_name" mem on mem."id" = x."author_id") as "participants!: String",
                  (select json_group_array(distinct mt."tag") from "message_tag" mt
                   join "message" tm on tm."seq" = mt."message_seq"
                   where tm."thread_id" = t."thread_id") as "tags!: String",
                  (select count(*) from "message" pm
                   where pm."thread_id" = t."thread_id"
                     and exists (select 1 from "delivery" d
                                 where d."message_seq" = pm."seq"
                                   and d."acknowledged_at" is null)) as "pending!: i64"
           from (select "thread_id", min("seq") as "first_seq", max("seq") as "last_seq",
                        count(*) as "messages"
                 from "message" group by "thread_id") t
           where ($1 is null or t."last_seq" < $1)
             and exists (
                 select 1 from "message" m
                 where m."thread_id" = t."thread_id"
                   and ($2 is null or exists (select 1 from "message_tag" mt
                                              where mt."message_seq" = m."seq" and mt."tag" = $2))
                   and ($3 is null or m."author_id" = $3)
                   and ($4 is null or (m."group_id" is not null) = $4)
                   and ($5 is null or exists (select 1 from "delivery" d
                                              where d."message_seq" = m."seq"
                                                and d."acknowledged_at" is null) = $5)
                   and ($6 is null or m."seq" in (select s."rowid" from "message_search" s
                                                  where s."message_search" match $6)))
           order by t."last_seq" desc limit $7"#,
        before,
        filter.tag,
        filter.from,
        filter.private,
        filter.pending,
        filter.expression,
        limit + 1
    )
    .fetch_all(&mut *conn)
    .await
    .context("reading a page of threads")?;
    let more = i64::try_from(rows.len()).is_ok_and(|n| n > limit);
    let kept = usize::try_from(limit).context("the page size")?;
    let rows: Vec<_> = rows.into_iter().take(kept).collect();

    let wanted: Vec<i64> = rows
        .iter()
        .flat_map(|row| [row.first_seq, row.last_seq])
        .collect();
    let messages = messages_by_seq(conn, &wanted).await?;

    let mut heads = Vec::with_capacity(rows.len());
    for row in rows {
        let mut participants: Vec<Participant> =
            serde_json::from_str(&row.participants).context("reading a thread's authors")?;
        participants.sort_by_key(|participant| participant.seq);
        let mut tags: Vec<String> =
            serde_json::from_str(&row.tags).context("reading a thread's tags")?;
        tags.sort();
        let latest = messages
            .get(&row.last_seq)
            .cloned()
            .context("a thread's latest message went missing")?;
        let first = messages
            .get(&row.first_seq)
            .cloned()
            .context("a thread's first message went missing")?;
        heads.push(ThreadHead {
            seq: row.last_seq,
            first,
            latest,
            messages: row.messages,
            pending: row.pending,
            participants: participants
                .into_iter()
                .map(|participant| Author {
                    id: participant.id,
                    name: participant.name,
                })
                .collect(),
            tags,
        });
    }
    Ok((heads, more))
}

/// The messages with these `seq`s, by `seq`, private ones included.
#[cfg(feature = "web")]
async fn messages_by_seq(
    conn: &mut SqliteConnection,
    seqs: &[i64],
) -> Result<std::collections::HashMap<i64, Message>> {
    let wanted = serde_json::to_string(seqs).context("listing the messages wanted")?;
    sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  case when m."group_id" is not null then
                      (select json_group_array(g."member_id") from "private_group_member" g
                       where g."group_id" = m."group_id" and g."member_id" <> m."author_id")
                  end as "to_json?: String"
           from "message" m left join "member_name" a on a."id" = m."author_id"
           where m."seq" in (select "value" from json_each($1))"#,
        wanted
    )
    .fetch_all(conn)
    .await
    .context("reading the threads' messages")?
    .into_iter()
    .map(|row| {
        let seq = row.seq;
        row.into_message().map(|message| (seq, message))
    })
    .collect()
}

/// One message of any kind, private ones included, for the operator console: its compact form and
/// its full text (`None` when it has none). `None` when there is no such message.
#[cfg(feature = "web")]
pub(crate) async fn operator_view(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<Option<(Message, Option<String>)>> {
    let row = sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  case when m."group_id" is not null then
                      (select json_group_array(g."member_id") from "private_group_member" g
                       where g."group_id" = m."group_id" and g."member_id" <> m."author_id")
                  end as "to_json?: String"
           from "message" m left join "member_name" a on a."id" = m."author_id"
           where m."id" = $1"#,
        id
    )
    .fetch_optional(&mut *conn)
    .await
    .context("reading the message")?;
    let Some(row) = row else { return Ok(None) };
    let full = sqlx::query_scalar!(r#"select "full" from "message" where "id" = $1"#, id)
        .fetch_one(&mut *conn)
        .await
        .context("reading the full text")?;
    Ok(Some((row.into_message()?, full)))
}

/// Every message of the thread whose root is `thread_id`, private ones included, oldest first: by
/// `seq`, never by the time text. Empty when there is no such thread.
#[cfg(feature = "web")]
pub(crate) async fn thread(conn: &mut SqliteConnection, thread_id: &str) -> Result<Vec<Message>> {
    sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  case when m."group_id" is not null then
                      (select json_group_array(g."member_id") from "private_group_member" g
                       where g."group_id" = m."group_id" and g."member_id" <> m."author_id")
                  end as "to_json?: String"
           from "message" m left join "member_name" a on a."id" = m."author_id"
           where m."thread_id" = $1
           order by m."seq""#,
        thread_id
    )
    .fetch_all(conn)
    .await
    .context("reading the thread")?
    .into_iter()
    .map(Row::into_message)
    .collect()
}

/// The messages `member_id` can see that match `search`, best match first (FTS5's `rank`, which
/// is bm25), at most `search.limit`.
/// Visibility is the `message_visible` join, the same as everywhere a member is shown messages:
/// the index holds every message's words, and only this join decides whose they are to read.
/// Equally good matches come newest first, by `seq`, never by send time.
pub(crate) async fn search(
    conn: &mut SqliteConnection,
    member_id: &str,
    search: &Search,
) -> Result<Vec<Message>> {
    let tags_json = serde_json::to_string(&search.tags).context("writing the tags")?;
    let since = search.since.map(ToSqlx::to_sqlx);
    sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  case when m."group_id" is not null then
                      (select json_group_array(g."member_id") from "private_group_member" g
                       where g."group_id" = m."group_id" and g."member_id" <> m."author_id")
                  end as "to_json?: String"
           from "message_search" s
           join "message" m on m."seq" = s."rowid"
           join "message_visible" v on v."message_seq" = m."seq" and v."member_id" = $1
           left join "member_name" a on a."id" = m."author_id"
           where s."message_search" match $2
             and not exists (select 1 from json_each($3) j
                             where not exists (select 1 from "message_tag" t
                                               where t."message_seq" = m."seq"
                                                 and t."tag" = j."value"))
             and ($4 is null or m."author_id" = $4)
             and ($5 is null or unixepoch(m."sent_at", 'subsec') >= unixepoch($5, 'subsec'))
           order by s."rank", m."seq" desc limit $6"#,
        member_id,
        search.expression,
        tags_json,
        search.from,
        since,
        search.limit
    )
    .fetch_all(conn)
    .await
    .context("searching the messages")?
    .into_iter()
    .map(Row::into_message)
    .collect()
}

/// How many messages `member_id` can see use each tag.
pub(crate) async fn tag_counts(
    conn: &mut SqliteConnection,
    member_id: &str,
) -> Result<BTreeMap<String, i64>> {
    let rows = sqlx::query!(
        r#"select t."tag", count(*) as "count!: i64" from "message_tag" t
           join "message_visible" v on v."message_seq" = t."message_seq" and v."member_id" = $1
           group by t."tag""#,
        member_id
    )
    .fetch_all(conn)
    .await
    .context("counting the tags")?;
    Ok(rows.into_iter().map(|row| (row.tag, row.count)).collect())
}

/// The messages with these ids that `member_id` can see, in full and in the order asked for; an id
/// the member can't see (no such message, a private one it isn't in, or one retention removed) is
/// left out, so the member can't tell which.
pub(crate) async fn full(
    conn: &mut SqliteConnection,
    member_id: &str,
    ids: &[String],
) -> Result<Vec<FullMessage>> {
    let ids_json = serde_json::to_string(ids).context("writing the ids")?;
    let rows = sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  case when m."group_id" is not null then
                      (select json_group_array(g."member_id") from "private_group_member" g
                       where g."group_id" = m."group_id" and g."member_id" <> m."author_id")
                  end as "to_json?: String"
           from "message" m
           join "message_visible" v on v."message_seq" = m."seq" and v."member_id" = $2
           left join "member_name" a on a."id" = m."author_id"
           where m."id" in (select "value" from json_each($1))"#,
        ids_json,
        member_id
    )
    .fetch_all(&mut *conn)
    .await
    .context("reading the messages")?;
    let texts: HashMap<String, String> = sqlx::query!(
        r#"select m."id", m."full" as "full!" from "message" m
           join "message_visible" v on v."message_seq" = m."seq" and v."member_id" = $2
           where m."full" is not null and m."id" in (select "value" from json_each($1))"#,
        ids_json,
        member_id
    )
    .fetch_all(&mut *conn)
    .await
    .context("reading the full texts")?
    .into_iter()
    .map(|row| (row.id, row.full))
    .collect();
    let mut mentions: HashMap<String, Vec<Author>> = HashMap::new();
    for row in sqlx::query!(
        r#"select m."id", mm."member_id", a."name"
           from "message_mention" mm
           join "message" m on m."seq" = mm."message_seq"
           join "message_visible" v on v."message_seq" = m."seq" and v."member_id" = $2
           left join "member_name" a on a."id" = mm."member_id"
           where m."id" in (select "value" from json_each($1))
           order by mm."member_id""#,
        ids_json,
        member_id
    )
    .fetch_all(&mut *conn)
    .await
    .context("reading the mentions")?
    {
        mentions.entry(row.id).or_default().push(Author {
            id: row.member_id,
            name: row.name,
        });
    }
    let mut receipts = delivery::receipts(&mut *conn, member_id, ids).await?;
    let mut by_id = HashMap::new();
    for row in rows {
        let own = row.author_id == member_id;
        let message = row.into_message()?;
        let full = texts.get(&message.id).cloned();
        let mentions = mentions.remove(&message.id).unwrap_or_default();
        let receipts = own.then(|| receipts.remove(&message.id).unwrap_or_default());
        by_id.insert(
            message.id.clone(),
            FullMessage {
                message,
                full,
                mentions,
                receipts,
            },
        );
    }
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

/// What `read` brings under each followed tag: by the tag's name.
pub(crate) type Following = BTreeMap<String, Vec<Message>>;

/// The newest message's `seq`, or 0 when there is none.
pub(crate) async fn latest_seq(conn: &mut SqliteConnection) -> Result<i64> {
    sqlx::query_scalar!(r#"select coalesce(max("seq"), 0) as "seq!: i64" from "message""#)
        .fetch_one(conn)
        .await
        .context("finding the newest message")
}

/// The messages for `member_id` that it has not acknowledged, oldest first: what `read` returns as
/// `forYou`, every time, until each is acknowledged. Made when a message is sent (`delivery`), so
/// the member is in the message's group, is mentioned or is in its thread: all of them visible
/// to it.
pub(crate) async fn pending(conn: &mut SqliteConnection, member_id: &str) -> Result<Vec<Message>> {
    sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  case when m."group_id" is not null then
                      (select json_group_array(g."member_id") from "private_group_member" g
                       where g."group_id" = m."group_id" and g."member_id" <> m."author_id")
                  end as "to_json?: String"
           from "delivery" d
           join "message" m on m."seq" = d."message_seq"
           left join "member_name" a on a."id" = m."author_id"
           where d."member_id" = $1 and d."acknowledged_at" is null
           order by m."seq""#,
        member_id
    )
    .fetch_all(conn)
    .await
    .context("reading the pending messages")?
    .into_iter()
    .map(Row::into_message)
    .collect()
}

/// The messages for `member_id` that it has not acknowledged, newest first, at most `limit`: the
/// operator console's look at what is waiting for a member. The total is
/// [`delivery::pending_count`].
#[cfg(feature = "web")]
pub(crate) async fn pending_newest(
    conn: &mut SqliteConnection,
    member_id: &str,
    limit: i64,
) -> Result<Vec<Message>> {
    sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  case when m."group_id" is not null then
                      (select json_group_array(g."member_id") from "private_group_member" g
                       where g."group_id" = m."group_id" and g."member_id" <> m."author_id")
                  end as "to_json?: String"
           from "delivery" d
           join "message" m on m."seq" = d."message_seq"
           left join "member_name" a on a."id" = m."author_id"
           where d."member_id" = $1 and d."acknowledged_at" is null
           order by m."seq" desc limit $2"#,
        member_id,
        limit
    )
    .fetch_all(conn)
    .await
    .context("reading the pending messages")?
    .into_iter()
    .map(Row::into_message)
    .collect()
}

/// The messages `member_id` wrote, private ones included, newest first, at most `limit`: by
/// `seq`, never by the time text.
#[cfg(feature = "web")]
pub(crate) async fn sent_by(
    conn: &mut SqliteConnection,
    member_id: &str,
    limit: i64,
) -> Result<Vec<Message>> {
    sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  case when m."group_id" is not null then
                      (select json_group_array(g."member_id") from "private_group_member" g
                       where g."group_id" = m."group_id" and g."member_id" <> m."author_id")
                  end as "to_json?: String"
           from "message" m left join "member_name" a on a."id" = m."author_id"
           where m."author_id" = $1
           order by m."seq" desc limit $2"#,
        member_id,
        limit
    )
    .fetch_all(conn)
    .await
    .context("reading the messages the member sent")?
    .into_iter()
    .map(Row::into_message)
    .collect()
}

/// What one page of the following list holds.
#[derive(Debug, Default)]
pub(crate) struct Page {
    /// The messages, oldest first within each tag.
    pub(crate) following: Following,
    /// The `seq` of the last message the page passed, or `None` when it held none.
    last_seq: Option<i64>,
    /// Whether more messages are waiting after this page.
    pub(crate) more: bool,
}

/// At most `limit` of the public messages after `cursor` that carry a tag `member_id` follows and
/// weren't written by it, oldest first, grouped by tag. A message with several followed tags is
/// under the first of them alphabetically, so it comes once. A message that is for the member (it
/// mentions or replies to it) is left out: `read` returns it as `forYou`.
pub(crate) async fn following_after(
    conn: &mut SqliteConnection,
    member_id: &str,
    follows: &[String],
    cursor: i64,
    limit: i64,
) -> Result<Page> {
    // One more than the page, to know whether there is another.
    let rows = sqlx::query_as!(
        Row,
        r#"select m."seq", m."id", m."author_id", a."name" as "author_name", m."short",
                  m."full_chars", m."sent_at",
                  (select json_group_array(t."tag") from "message_tag" t
                   where t."message_seq" = m."seq") as "tags!: String",
                  m."reply_to_id", m."thread_id",
                  null as "to_json?: String"
           from "message" m left join "member_name" a on a."id" = m."author_id"
           where m."seq" > $2 and m."author_id" <> $1 and m."group_id" is null
             and exists (select 1 from "message_tag" t
                         join "member_follow" f on f."tag" = t."tag"
                         where t."message_seq" = m."seq" and f."member_id" = $1)
             and not exists (select 1 from "delivery" d
                             where d."message_seq" = m."seq" and d."member_id" = $1)
           order by m."seq" limit $3"#,
        member_id,
        cursor,
        limit.saturating_add(1)
    )
    .fetch_all(conn)
    .await
    .context("reading what the member follows")?;
    let mut page = Page {
        more: rows.len() > usize::try_from(limit).unwrap_or(usize::MAX),
        ..Page::default()
    };
    for row in rows
        .into_iter()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
    {
        page.last_seq = Some(row.seq);
        let message = row.into_message()?;
        // The tags are sorted, so the first one followed is the first alphabetically.
        if let Some(tag) = message.tags.iter().find(|tag| follows.contains(tag)) {
            page.following.entry(tag.clone()).or_default().push(message);
        }
    }
    Ok(page)
}

/// What `read` returns without ids: up to `limit` messages of the following list since the
/// member's cursor, then the cursor moved past them. When that is everything there is, the cursor
/// goes to the newest message on the board; otherwise only past the last one returned, and the
/// page says there is more. Run it in a transaction that took the write lock first
/// (`begin immediate`), so no message lands between reading the list and moving the cursor.
pub(crate) async fn catch_up(
    conn: &mut SqliteConnection,
    member_id: &str,
    limit: i64,
) -> Result<Page> {
    let cursor = follow::cursor(conn, member_id).await?;
    let follows = follow::of(conn, member_id).await?;
    let latest = latest_seq(conn).await?;
    let page = following_after(conn, member_id, &follows, cursor, limit).await?;
    let moved = if page.more {
        page.last_seq.unwrap_or(cursor)
    } else {
        latest
    };
    if moved > cursor {
        follow::set_cursor(conn, member_id, moved).await?;
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sqlx::SqlitePool;

    use jiff::Timestamp;
    use sqlx::SqliteConnection;

    use super::{
        CheckError, Draft, Message, SendError, Sent, catch_up, check_draft, check_tags,
        following_after, full, pending, recent, send, tag_counts,
    };
    use crate::clock::Clock;
    use crate::config::Limits;
    use crate::delivery::{self, AckError};
    use crate::follow;
    use crate::member::{self, Member};

    /// Sends a message and returns it.
    async fn add(
        conn: &mut SqliteConnection,
        now: Timestamp,
        author: &Member,
        draft: &Draft,
    ) -> Result<Message, SendError> {
        send(conn, now, author, draft)
            .await
            .map(|sent| sent.message)
    }

    /// A message from `author` to these members, privately.
    fn private(author: &Member, to: &[&Member], short: &str, labels: &[&str]) -> Draft {
        let to = to.iter().map(|member| member.id.clone()).collect();
        draft(short, None, labels)
            .addressed(&Limits::default(), &author.id, Some(to), None)
            .unwrap()
    }

    /// A reply from `author` to the message with this id.
    fn reply(author: &Member, to: &str, short: &str) -> Draft {
        draft(short, None, &[])
            .addressed(&Limits::default(), &author.id, None, Some(to.to_owned()))
            .unwrap()
    }

    fn now() -> Timestamp {
        Clock::frozen("2026-12-17T10:00:00Z").now()
    }

    fn ids(messages: &[Message]) -> Vec<&str> {
        messages.iter().map(|message| message.id.as_str()).collect()
    }

    async fn pending_ids(conn: &mut SqliteConnection, member: &Member) -> Vec<String> {
        let messages = pending(conn, &member.id).await.unwrap();
        messages.into_iter().map(|message| message.id).collect()
    }

    async fn sent(conn: &mut SqliteConnection, author: &Member, draft: &Draft) -> Sent {
        send(conn, now(), author, draft).await.unwrap()
    }

    fn refusal(error: &SendError) -> &'static str {
        match error {
            SendError::NotVisible(_) => "not_visible",
            SendError::UnknownMember(_) => "unknown_member",
            SendError::MentionOutsideGroup(_) => "mention_outside_group",
            SendError::Internal(_) => "internal",
        }
    }

    fn tags(tags: &[&str]) -> Vec<String> {
        tags.iter().map(|&tag| tag.to_owned()).collect()
    }

    fn draft(short: &str, full: Option<&str>, labels: &[&str]) -> Draft {
        check_draft(&Limits::default(), short, full, tags(labels)).unwrap()
    }

    async fn member(pool: &SqlitePool, name: &str) -> Member {
        let mut conn = pool.acquire().await.unwrap();
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        member::add(&mut conn, now, Some(name), false)
            .await
            .unwrap()
            .0
    }

    fn code(error: &CheckError) -> &'static str {
        match error {
            CheckError::Invalid(_) => "invalid",
            CheckError::TooLarge(_) => "too_large",
        }
    }

    #[test]
    fn a_short_of_281_characters_is_too_large_and_280_fits() {
        let limits = Limits::default();
        let at = check_draft(&limits, &"é".repeat(280), None, vec![]);
        assert!(at.is_ok());
        let over = check_draft(&limits, &"é".repeat(281), None, vec![]).unwrap_err();
        assert_eq!(code(&over), "too_large");
        let empty = check_draft(&limits, "  ", None, vec![]).unwrap_err();
        assert_eq!(code(&empty), "invalid");
    }

    #[test]
    fn a_full_is_limited_in_bytes_not_characters() {
        let limits = Limits {
            full_bytes: 10,
            ..Limits::default()
        };
        // Five two-byte characters are ten bytes; six are twelve.
        assert!(check_draft(&limits, "s", Some(&"é".repeat(5)), vec![]).is_ok());
        let over = check_draft(&limits, "s", Some(&"é".repeat(6)), vec![]).unwrap_err();
        assert_eq!(code(&over), "too_large");
        let empty = check_draft(&limits, "s", Some(" "), vec![]).unwrap_err();
        assert_eq!(code(&empty), "invalid");
    }

    #[test]
    fn tags_are_sorted_and_de_duplicated_and_must_have_the_spec_shape() {
        let limits = Limits::default();
        let kept = check_tags(&limits, tags(&["done", "billing", "done"]), 8, "tags").unwrap();
        assert_eq!(kept, ["billing", "done"]);
        for bad in ["", "Billing", "-x", "a b", "a_b", "#a", "é"] {
            let error = check_tags(&limits, tags(&[bad]), 8, "tags").unwrap_err();
            assert_eq!(code(&error), "invalid", "{bad:?}");
        }
        for good in ["a", "0", "a-b-", "9x"] {
            assert!(
                check_tags(&limits, tags(&[good]), 8, "tags").is_ok(),
                "{good}"
            );
        }
        let long = check_tags(&limits, vec!["a".repeat(33)], 8, "tags").unwrap_err();
        assert_eq!(code(&long), "too_large");
        assert!(check_tags(&limits, vec!["a".repeat(32)], 8, "tags").is_ok());
    }

    #[test]
    fn nine_tags_are_too_many_but_a_repeated_one_counts_once() {
        let limits = Limits::default();
        let nine: Vec<String> = (0..9).map(|n| format!("t{n}")).collect();
        let error = check_draft(&limits, "s", None, nine).unwrap_err();
        assert_eq!(code(&error), "too_large");
        let repeated = vec!["a".to_owned(); 20];
        assert_eq!(check_tags(&limits, repeated, 8, "tags").unwrap(), ["a"]);
    }

    #[sqlx::test]
    async fn messages_sent_in_the_same_millisecond_keep_the_order_they_were_sent_in(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let author = member(&pool, "a").await;
        let now = Clock::frozen("2026-12-17T10:00:00.123Z").now();
        let mut sent = Vec::new();
        for n in 0..20 {
            let message = add(&mut conn, now, &author, &draft(&format!("m{n}"), None, &[]))
                .await
                .unwrap();
            sent.push(message.id);
        }

        let newest_first: Vec<_> = recent(&mut conn, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|message| message.id)
            .collect();

        sent.reverse();
        assert_eq!(newest_first, sent);
        assert_eq!(recent(&mut conn, 3).await.unwrap().len(), 3);
    }

    #[sqlx::test]
    async fn a_stored_message_reads_back_compact_with_its_length_in_characters(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let author = member(&pool, "Claude Code").await;
        let now = Clock::frozen("2026-12-17T21:04:11Z").now();
        let with = add(
            &mut conn,
            now,
            &author,
            &draft("s", Some("héllo wörld ✅"), &["b", "a"]),
        )
        .await
        .unwrap();
        let without = add(&mut conn, now, &author, &draft("t", None, &[]))
            .await
            .unwrap();

        assert_eq!(with.full_chars, Some(13));
        assert_eq!(without.full_chars, None);
        assert_eq!(with.tags, ["a", "b"]);
        assert_eq!(with.thread, with.id);
        assert!(with.id.starts_with("msg_") && with.id.len() == 14);
        let stored = recent(&mut conn, 10).await.unwrap();
        assert_eq!(stored, vec![without, with]);
    }

    #[sqlx::test]
    async fn the_full_form_has_the_text_only_when_there_is_one_and_follows_the_ids_given(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let author = member(&pool, "a").await;
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        let one = add(
            &mut conn,
            now,
            &author,
            &draft("one", Some("long one"), &[]),
        )
        .await
        .unwrap();
        let two = add(&mut conn, now, &author, &draft("two", None, &[]))
            .await
            .unwrap();

        let asked = vec![two.id.clone(), "msg_0000000000".to_owned(), one.id.clone()];
        let found = full(&mut conn, &author.id, &asked).await.unwrap();

        assert_eq!(found.len(), 2);
        assert_eq!(
            (found[0].message.id.as_str(), found[0].full.as_deref()),
            (two.id.as_str(), None)
        );
        assert_eq!(found[1].full.as_deref(), Some("long one"));
    }

    #[sqlx::test]
    async fn a_removed_authors_messages_stay_and_have_no_name(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let author = member(&pool, "gone soon").await;
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        add(&mut conn, now, &author, &draft("still here", None, &["x"]))
            .await
            .unwrap();

        assert!(member::remove(&mut conn, now, &author.id).await.unwrap());

        let stored = recent(&mut conn, 10).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].from.id, author.id);
        assert_eq!(stored[0].from.name, None);
        assert_eq!(stored[0].tags, ["x"]);
    }

    #[sqlx::test]
    async fn tag_counts_count_messages_per_tag(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let author = member(&pool, "a").await;
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        for labels in [&["a", "b"][..], &["a"], &[]] {
            add(&mut conn, now, &author, &draft("s", None, labels))
                .await
                .unwrap();
        }

        let counts = tag_counts(&mut conn, &author.id).await.unwrap();

        assert_eq!(
            counts.into_iter().collect::<Vec<_>>(),
            [("a".into(), 2), ("b".into(), 1)]
        );
    }

    #[sqlx::test]
    async fn following_brings_other_members_messages_with_a_followed_tag_once_each(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let reader = member(&pool, "reader").await;
        let writer = member(&pool, "writer").await;
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        let follows = tags(&["billing", "urgent"]);
        follow::replace(&mut conn, &reader.id, &follows)
            .await
            .unwrap();
        let a = add(&mut conn, now, &writer, &draft("a", None, &["billing"]))
            .await
            .unwrap();
        add(&mut conn, now, &writer, &draft("other tag", None, &["ci"]))
            .await
            .unwrap();
        add(&mut conn, now, &writer, &draft("no tag", None, &[]))
            .await
            .unwrap();
        add(&mut conn, now, &reader, &draft("mine", None, &["billing"]))
            .await
            .unwrap();
        let both = add(
            &mut conn,
            now,
            &writer,
            &draft("both", None, &["urgent", "billing"]),
        )
        .await
        .unwrap();

        let got = following_after(&mut conn, &reader.id, &follows, 0, 100)
            .await
            .unwrap();

        let got = got.following;
        let ids = |tag: &str| got[tag].iter().map(|m| m.id.clone()).collect::<Vec<_>>();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(ids("billing"), [a.id, both.id]);
    }

    #[sqlx::test]
    async fn following_after_the_cursor_skips_what_was_passed(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let reader = member(&pool, "reader").await;
        let writer = member(&pool, "writer").await;
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        let follows = tags(&["x"]);
        follow::replace(&mut conn, &reader.id, &follows)
            .await
            .unwrap();
        add(&mut conn, now, &writer, &draft("old", None, &["x"]))
            .await
            .unwrap();
        let passed = super::latest_seq(&mut conn).await.unwrap();
        let new = add(&mut conn, now, &writer, &draft("new", None, &["x"]))
            .await
            .unwrap();

        let got = following_after(&mut conn, &reader.id, &follows, passed, 100)
            .await
            .unwrap();

        assert_eq!(
            got.following["x"].iter().map(|m| &m.id).collect::<Vec<_>>(),
            [&new.id]
        );
    }

    #[sqlx::test]
    async fn catching_up_moves_the_cursor_past_everything_so_nothing_comes_twice(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let reader = member(&pool, "reader").await;
        let writer = member(&pool, "writer").await;
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        follow::replace(&mut conn, &reader.id, &tags(&["x"]))
            .await
            .unwrap();
        add(&mut conn, now, &writer, &draft("one", None, &["x"]))
            .await
            .unwrap();
        add(&mut conn, now, &writer, &draft("elsewhere", None, &["y"]))
            .await
            .unwrap();

        let first = catch_up(&mut conn, &reader.id, 100).await.unwrap();
        let again = catch_up(&mut conn, &reader.id, 100).await.unwrap();

        assert_eq!(first.following["x"].len(), 1);
        assert!(again.following.is_empty());
        assert_eq!(
            follow::cursor(&mut conn, &reader.id).await.unwrap(),
            super::latest_seq(&mut conn).await.unwrap()
        );
    }

    #[sqlx::test]
    async fn catching_up_in_pages_moves_the_cursor_only_past_what_was_returned(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let reader = member(&pool, "reader").await;
        let writer = member(&pool, "writer").await;
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        follow::replace(&mut conn, &reader.id, &tags(&["x"]))
            .await
            .unwrap();
        let mut sent = Vec::new();
        for n in 0..5 {
            let message = add(
                &mut conn,
                now,
                &writer,
                &draft(&format!("m{n}"), None, &["x"]),
            )
            .await
            .unwrap();
            sent.push(message.id);
        }

        let mut got = Vec::new();
        let mut pages = Vec::new();
        loop {
            let page = catch_up(&mut conn, &reader.id, 2).await.unwrap();
            pages.push((
                page.following.values().map(Vec::len).sum::<usize>(),
                page.more,
            ));
            got.extend(page.following.into_values().flatten().map(|m| m.id));
            if !pages.last().unwrap().1 {
                break;
            }
        }

        assert_eq!(pages, [(2, true), (2, true), (1, false)]);
        assert_eq!(got, sent);
        assert!(
            catch_up(&mut conn, &reader.id, 2)
                .await
                .unwrap()
                .following
                .is_empty()
        );
    }
    #[sqlx::test]
    async fn a_private_message_is_seen_only_by_its_group_in_every_list(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b, c) = (
            member(&pool, "a").await,
            member(&pool, "b").await,
            member(&pool, "c").await,
        );
        let follows = tags(&["x"]);
        for who in [&b, &c] {
            follow::replace(&mut conn, &who.id, &follows).await.unwrap();
        }
        let secret = sent(&mut conn, &a, &private(&a, &[&b], "secret", &["x"])).await;
        let open = sent(&mut conn, &a, &draft("open", None, &["x"])).await;

        // Public lists never hold it, for anyone.
        assert_eq!(
            ids(&recent(&mut conn, 10).await.unwrap()),
            [open.message.id.as_str()]
        );
        for who in [&b, &c] {
            let page = following_after(&mut conn, &who.id, &follows, 0, 100)
                .await
                .unwrap();
            assert_eq!(
                page.following["x"],
                std::slice::from_ref(&open.message),
                "{}",
                who.id
            );
        }
        // The tag counts and lookups by id show it to the group and nobody else.
        let counts = |who: &Member| tag_counts_of(&pool, who.id.clone());
        assert_eq!(counts(&a).await, 2);
        assert_eq!(counts(&b).await, 2);
        assert_eq!(counts(&c).await, 1);
        let asked = vec![secret.message.id.clone()];
        for (who, found) in [(&a, 1), (&b, 1), (&c, 0)] {
            let got = full(&mut conn, &who.id, &asked).await.unwrap();
            assert_eq!(got.len(), found, "{}", who.id);
        }
        assert_eq!(secret.message.to, Some(vec![b.id.clone()]));
    }

    async fn tag_counts_of(pool: &SqlitePool, member_id: String) -> i64 {
        let mut conn = pool.acquire().await.unwrap();
        tag_counts(&mut conn, &member_id).await.unwrap()["x"]
    }

    #[sqlx::test]
    async fn the_same_members_are_one_group_whoever_writes_to_whom(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b, c) = (
            member(&pool, "a").await,
            member(&pool, "b").await,
            member(&pool, "c").await,
        );
        sent(&mut conn, &a, &private(&a, &[&b], "one", &[])).await;
        sent(&mut conn, &b, &private(&b, &[&a], "two", &[])).await;
        sent(&mut conn, &a, &private(&a, &[&b, &c], "three", &[])).await;

        let groups = sqlx::query_scalar!(r#"select count(*) as "n!: i64" from "private_group""#)
            .fetch_one(&mut *conn)
            .await
            .unwrap();

        assert_eq!(groups, 2);
    }

    #[sqlx::test]
    async fn a_reply_has_its_roots_thread_and_group_and_is_private_to_the_same_members(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b, c) = (
            member(&pool, "a").await,
            member(&pool, "b").await,
            member(&pool, "c").await,
        );
        let root = sent(&mut conn, &a, &private(&a, &[&b], "root", &[]))
            .await
            .message;

        let answer = sent(&mut conn, &b, &reply(&b, &root.id, "answer"))
            .await
            .message;
        let again = sent(&mut conn, &a, &reply(&a, &answer.id, "again"))
            .await
            .message;

        assert_eq!(answer.reply_to.as_deref(), Some(root.id.as_str()));
        assert_eq!(answer.thread, root.id);
        assert_eq!(again.reply_to.as_deref(), Some(answer.id.as_str()));
        assert_eq!(again.thread, root.id);
        // A reply lists the group without its own author.
        assert_eq!(answer.to, Some(vec![a.id.clone()]));
        assert_eq!(again.to, Some(vec![b.id.clone()]));
        let asked = vec![answer.id.clone(), again.id.clone()];
        assert_eq!(full(&mut conn, &c.id, &asked).await.unwrap().len(), 0);
        assert_eq!(full(&mut conn, &b.id, &asked).await.unwrap().len(), 2);
        // The outsider can't reply: it can't see what it would answer.
        let refused = send(&mut conn, now(), &c, &reply(&c, &root.id, "hi"))
            .await
            .unwrap_err();
        assert_eq!(refusal(&refused), "not_visible");
        let missing = send(&mut conn, now(), &c, &reply(&c, "msg_0000000000", "hi"))
            .await
            .unwrap_err();
        assert_eq!(refusal(&missing), "not_visible");
    }

    #[test]
    fn a_reply_cant_set_to_and_to_is_not_empty_not_you_and_within_the_limit() {
        let limits = Limits::default();
        let base = || draft("s", None, &[]);
        let to = |ids: &[&str]| Some(tags(ids));

        let with_reply = base().addressed(
            &limits,
            "m_aaaaaa",
            to(&["m_bbbbbb"]),
            Some("msg_0123456789".into()),
        );
        let empty = base().addressed(&limits, "m_aaaaaa", to(&[]), None);
        let myself = base().addressed(&limits, "m_aaaaaa", to(&["m_aaaaaa"]), None);
        let crowd: Vec<String> = (0..33).map(|n| format!("m_{n:06}")).collect();
        let many = base().addressed(&limits, "m_aaaaaa", Some(crowd.clone()), None);
        let at_the_limit = base().addressed(&limits, "m_aaaaaa", Some(crowd[..32].to_vec()), None);
        let repeated = base()
            .addressed(&limits, "m_aaaaaa", to(&["m_bbbbbb", "m_bbbbbb"]), None)
            .unwrap();

        assert_eq!(code(&with_reply.unwrap_err()), "invalid");
        assert_eq!(code(&empty.unwrap_err()), "invalid");
        assert_eq!(code(&myself.unwrap_err()), "invalid");
        assert_eq!(code(&many.unwrap_err()), "too_large");
        assert!(at_the_limit.is_ok());
        assert_eq!(repeated.to, Some(tags(&["m_bbbbbb"])));
    }

    #[sqlx::test]
    async fn an_unknown_recipient_is_refused_and_stores_nothing(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b) = (member(&pool, "a").await, member(&pool, "b").await);
        let to = vec![b.id.clone(), "m_zzzzzz".to_owned()];
        let draft = draft("s", None, &[])
            .addressed(&Limits::default(), &a.id, Some(to), None)
            .unwrap();

        let error = send(&mut conn, now(), &a, &draft).await.unwrap_err();

        assert_eq!(refusal(&error), "unknown_member");
        assert!(error.to_string().contains("m_zzzzzz"));
        assert!(!error.to_string().contains(&b.id));
        assert_eq!(super::latest_seq(&mut conn).await.unwrap(), 0);
    }

    #[sqlx::test]
    async fn a_mention_outside_a_private_group_is_refused_and_one_inside_is_not(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b, c) = (
            member(&pool, "a").await,
            member(&pool, "b").await,
            member(&pool, "c").await,
        );
        let outside = draft(&format!("hi @{}", c.id), None, &[])
            .addressed(&Limits::default(), &a.id, Some(vec![b.id.clone()]), None)
            .unwrap();
        let inside = draft(
            &format!("hi @{}", b.id),
            Some(&format!("and @{}", a.id)),
            &[],
        )
        .addressed(&Limits::default(), &a.id, Some(vec![b.id.clone()]), None)
        .unwrap();

        let refused = send(&mut conn, now(), &a, &outside).await.unwrap_err();
        let allowed = sent(&mut conn, &a, &inside).await;

        assert_eq!(refusal(&refused), "mention_outside_group");
        assert!(refused.to_string().contains(&c.id));
        assert_eq!(super::latest_seq(&mut conn).await.unwrap(), 1);
        assert_eq!(allowed.unknown_mentions, Vec::<String>::new());
        // `c` was never told.
        assert_eq!(pending_ids(&mut conn, &c).await, Vec::<String>::new());
    }

    #[sqlx::test]
    async fn a_mention_of_nobody_is_reported_and_of_a_member_makes_the_message_for_them(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b, c) = (
            member(&pool, "a").await,
            member(&pool, "b").await,
            member(&pool, "c").await,
        );
        let text = format!("@{} @m_zzzzzz and myself @{}", b.id, a.id);
        let mentioning = draft(&text, Some(&format!("also @{}", c.id)), &[]);

        let result = sent(&mut conn, &a, &mentioning).await;

        assert_eq!(result.unknown_mentions, ["m_zzzzzz"]);
        for who in [&b, &c] {
            assert_eq!(
                ids(&pending(&mut conn, &who.id).await.unwrap()),
                [result.message.id.as_str()]
            );
        }
        assert_eq!(pending_ids(&mut conn, &a).await, Vec::<String>::new());
        let found = full(&mut conn, &a.id, std::slice::from_ref(&result.message.id))
            .await
            .unwrap();
        let mut mentioned = vec![b.id.as_str(), c.id.as_str()];
        mentioned.sort_unstable();
        let got: Vec<&str> = found[0].mentions.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(got, mentioned);
        assert!(found[0].mentions.iter().all(|m| m.name.is_some()));
    }

    #[sqlx::test]
    async fn a_reply_is_for_those_who_wrote_in_the_thread_and_acknowledges_what_it_answers(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b, c, d) = (
            member(&pool, "a").await,
            member(&pool, "b").await,
            member(&pool, "c").await,
            member(&pool, "d").await,
        );
        let root = sent(&mut conn, &a, &draft("root", None, &["t"]))
            .await
            .message;
        let from_b = sent(&mut conn, &b, &reply(&b, &root.id, "b")).await.message;
        let from_c = sent(&mut conn, &c, &reply(&c, &from_b.id, "c"))
            .await
            .message;

        assert_eq!(
            ids(&pending(&mut conn, &a.id).await.unwrap()),
            [from_b.id.as_str(), from_c.id.as_str()]
        );
        assert_eq!(
            ids(&pending(&mut conn, &b.id).await.unwrap()),
            [from_c.id.as_str()]
        );
        assert_eq!(pending_ids(&mut conn, &c).await, Vec::<String>::new());
        assert_eq!(pending_ids(&mut conn, &d).await, Vec::<String>::new());

        // `a` answers `c`: that acknowledges `c`'s message for `a`, and only that one.
        let from_a = sent(&mut conn, &a, &reply(&a, &from_c.id, "a"))
            .await
            .message;

        assert_eq!(
            ids(&pending(&mut conn, &a.id).await.unwrap()),
            [from_b.id.as_str()]
        );
        assert_eq!(
            ids(&pending(&mut conn, &c.id).await.unwrap()),
            [from_a.id.as_str()]
        );
    }

    #[sqlx::test]
    async fn a_recipient_who_replies_anywhere_in_the_thread_has_replied_and_keeps_its_emoji(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b, c) = (
            member(&pool, "a").await,
            member(&pool, "b").await,
            member(&pool, "c").await,
        );
        let root = sent(&mut conn, &a, &private(&a, &[&b, &c], "root", &[]))
            .await
            .message;
        let from_c = sent(&mut conn, &c, &reply(&c, &root.id, "c")).await.message;
        delivery::acknowledge(
            &mut conn,
            now(),
            &b.id,
            std::slice::from_ref(&root.id),
            Some("👀"),
        )
        .await
        .unwrap();
        // `b` answers `c`, not the root, and is still shown as having replied to the root.
        sent(&mut conn, &b, &reply(&b, &from_c.id, "b")).await;

        let ids = vec![root.id.clone(), from_c.id.clone()];
        let found = full(&mut conn, &a.id, &ids).await.unwrap();

        let states: BTreeMap<_, _> = found[0]
            .receipts
            .as_ref()
            .unwrap()
            .iter()
            .map(|r| (r.member.id.as_str(), (r.state, r.emoji.as_deref())))
            .collect();
        assert_eq!(
            states,
            BTreeMap::from([
                (b.id.as_str(), (delivery::State::Replied, Some("👀"))),
                (c.id.as_str(), (delivery::State::Replied, None)),
            ])
        );
        // `c`'s own message was for `a` and `b`; `a` didn't write it, so no receipts.
        assert!(found[1].receipts.is_none());
    }

    #[sqlx::test]
    async fn pending_messages_stay_until_acknowledged_and_acknowledging_again_replaces_the_emoji(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b) = (member(&pool, "a").await, member(&pool, "b").await);
        let one = sent(&mut conn, &a, &private(&a, &[&b], "one", &[]))
            .await
            .message;
        let two = sent(&mut conn, &a, &private(&a, &[&b], "two", &[]))
            .await
            .message;

        delivery::mark_pending_seen(&mut conn, now(), &b.id)
            .await
            .unwrap();
        let still = pending(&mut conn, &b.id).await.unwrap();
        delivery::acknowledge(
            &mut conn,
            now(),
            &b.id,
            std::slice::from_ref(&one.id),
            Some("👀"),
        )
        .await
        .unwrap();
        delivery::acknowledge(
            &mut conn,
            now(),
            &b.id,
            std::slice::from_ref(&one.id),
            Some("✅"),
        )
        .await
        .unwrap();

        assert_eq!(ids(&still), [one.id.as_str(), two.id.as_str()]);
        assert_eq!(
            ids(&pending(&mut conn, &b.id).await.unwrap()),
            [two.id.as_str()]
        );
        let emoji = sqlx::query_scalar!(
            r#"select "emoji" from "delivery" d join "message" m on m."seq" = d."message_seq"
               where m."id" = $1 and d."member_id" = $2"#,
            one.id,
            b.id
        )
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert_eq!(emoji.as_deref(), Some("✅"));
    }

    #[sqlx::test]
    async fn acknowledging_what_isnt_for_you_or_cant_be_seen_is_refused_and_changes_nothing(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b, c) = (
            member(&pool, "a").await,
            member(&pool, "b").await,
            member(&pool, "c").await,
        );
        let mine = sent(&mut conn, &a, &private(&a, &[&b], "mine", &[]))
            .await
            .message;
        let open = sent(&mut conn, &a, &draft("open", None, &[])).await.message;

        let hidden = delivery::acknowledge(
            &mut conn,
            now(),
            &c.id,
            std::slice::from_ref(&mine.id),
            None,
        )
        .await;
        let public = delivery::acknowledge(
            &mut conn,
            now(),
            &c.id,
            std::slice::from_ref(&open.id),
            None,
        )
        .await;
        let partly = delivery::acknowledge(
            &mut conn,
            now(),
            &b.id,
            &[mine.id.clone(), open.id.clone()],
            None,
        )
        .await;

        assert!(matches!(hidden, Err(AckError::NotVisible(_))));
        assert!(matches!(public, Err(AckError::NotForYou(_))));
        assert!(matches!(partly, Err(AckError::NotForYou(_))));
        assert_eq!(pending(&mut conn, &b.id).await.unwrap().len(), 1);
    }

    #[sqlx::test]
    async fn a_message_for_you_is_never_in_following_even_with_a_followed_tag(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b) = (member(&pool, "a").await, member(&pool, "b").await);
        let follows = tags(&["t"]);
        follow::replace(&mut conn, &b.id, &follows).await.unwrap();
        let text = format!("@{} look", b.id);
        let both = sent(&mut conn, &a, &draft(&text, None, &["t"]))
            .await
            .message;
        let plain = sent(&mut conn, &a, &draft("plain", None, &["t"]))
            .await
            .message;

        let page = catch_up(&mut conn, &b.id, 100).await.unwrap();

        assert_eq!(page.following["t"], [plain]);
        assert_eq!(
            ids(&pending(&mut conn, &b.id).await.unwrap()),
            [both.id.as_str()]
        );
    }

    #[sqlx::test]
    async fn the_inbox_carries_a_message_once_and_counts_what_is_pending_and_followed(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b) = (member(&pool, "a").await, member(&pool, "b").await);
        follow::replace(&mut conn, &b.id, &tags(&["t", "u"]))
            .await
            .unwrap();
        let direct = sent(&mut conn, &a, &private(&a, &[&b], "direct", &["t"]))
            .await
            .message;
        sent(&mut conn, &a, &draft("public", None, &["t", "u"])).await;
        sent(&mut conn, &a, &draft("other", None, &["u"])).await;

        let first = delivery::inbox(&mut conn, now(), &b.id, 10).await.unwrap();
        let second = delivery::inbox(&mut conn, now(), &b.id, 10).await.unwrap();

        assert_eq!(first.new.len(), 1);
        assert_eq!(first.new[0].id, direct.id);
        assert_eq!(first.pending, 1);
        assert_eq!(
            first.following.into_iter().collect::<Vec<_>>(),
            [("t".into(), 1), ("u".into(), 2)]
        );
        assert_eq!(second.new, []);
        assert_eq!(second.pending, 1);
    }

    #[sqlx::test]
    async fn the_inbox_carries_at_most_its_page_and_the_rest_in_the_next(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b) = (member(&pool, "a").await, member(&pool, "b").await);
        for n in 0..5 {
            sent(&mut conn, &a, &private(&a, &[&b], &format!("m{n}"), &[])).await;
        }

        let first = delivery::inbox(&mut conn, now(), &b.id, 3).await.unwrap();
        let second = delivery::inbox(&mut conn, now(), &b.id, 3).await.unwrap();
        let third = delivery::inbox(&mut conn, now(), &b.id, 3).await.unwrap();

        let shorts = |inbox: &delivery::Inbox| {
            inbox
                .new
                .iter()
                .map(|m| m.short.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(shorts(&first), ["m0", "m1", "m2"]);
        assert_eq!(shorts(&second), ["m3", "m4"]);
        assert_eq!(third.new, []);
        assert_eq!(third.pending, 5);
    }

    #[sqlx::test]
    async fn a_removed_members_deliveries_go_with_it_and_the_group_keeps_its_id(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b) = (member(&pool, "a").await, member(&pool, "b").await);
        let root = sent(&mut conn, &a, &private(&a, &[&b], "root", &[]))
            .await
            .message;

        assert!(member::remove(&mut conn, now(), &b.id).await.unwrap());
        let later = sent(&mut conn, &a, &reply(&a, &root.id, "still here"))
            .await
            .message;

        assert_eq!(later.to, Some(vec![b.id.clone()]));
        let rows = sqlx::query_scalar!(r#"select count(*) as "n!: i64" from "delivery""#)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }

    /// The ids of what `member` finds searching for `query`, best match first.
    async fn found(conn: &mut SqliteConnection, member: &Member, query: &str) -> Vec<String> {
        let search =
            crate::search::check(&Limits::default(), query, None, None, None, None).unwrap();
        let messages = super::search(conn, &member.id, &search).await.unwrap();
        messages.into_iter().map(|message| message.id).collect()
    }

    #[sqlx::test]
    async fn a_search_finds_words_in_short_and_in_full_and_stems_them(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let a = member(&pool, "a").await;
        let in_short = sent(&mut conn, &a, &draft("Fixed invoice rounding", None, &[])).await;
        let in_full = sent(
            &mut conn,
            &a,
            &draft("done", Some("the migration touches Ünïcode names"), &[]),
        )
        .await;
        sent(&mut conn, &a, &draft("unrelated", None, &[])).await;

        let short = vec![in_short.message.id.clone()];
        assert_eq!(found(&mut conn, &a, "invoice").await, short);
        assert_eq!(found(&mut conn, &a, "fix").await, short);
        assert_eq!(found(&mut conn, &a, "rounding invoice").await, short);
        let full = vec![in_full.message.id.clone()];
        assert_eq!(found(&mut conn, &a, "migration").await, full);
        assert_eq!(found(&mut conn, &a, "unicode").await, full);
        assert_eq!(
            found(&mut conn, &a, "invoice migration").await,
            Vec::<String>::new()
        );
        assert_eq!(found(&mut conn, &a, "nothing").await, Vec::<String>::new());
    }

    #[sqlx::test]
    async fn equally_good_matches_come_newest_first(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let a = member(&pool, "a").await;
        let mut ids = Vec::new();
        for n in 0..3 {
            let message = sent(&mut conn, &a, &draft(&format!("note {n}"), None, &[])).await;
            ids.push(message.message.id);
        }
        ids.reverse();
        assert_eq!(found(&mut conn, &a, "note").await, ids);
    }

    #[sqlx::test]
    async fn a_better_match_ranks_above_a_newer_weaker_one_and_above_an_older_one(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let a = member(&pool, "a").await;
        let weak_old = sent(&mut conn, &a, &draft("deploy went fine today", None, &[])).await;
        let strong = sent(&mut conn, &a, &draft("deploy deploy deploy", None, &[])).await;
        let weak_new = sent(
            &mut conn,
            &a,
            &draft("the deploy of the week went fine", None, &[]),
        )
        .await;

        let ids = found(&mut conn, &a, "deploy").await;

        assert_eq!(
            ids,
            [&strong, &weak_old, &weak_new].map(|sent| sent.message.id.clone())
        );
    }

    #[sqlx::test]
    async fn fts_syntax_in_a_query_is_only_words_and_never_an_error(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let a = member(&pool, "a").await;
        let odd = sent(
            &mut conn,
            &a,
            &draft("say \"hello\" NEAR the star* -dash c:d", None, &[]),
        )
        .await;

        for query in [
            "\"",
            "\"hello",
            "hello*",
            "NEAR",
            "NEAR(a b)",
            "-dash",
            "c:d",
            "a OR",
            "(",
            ")",
            "^hello",
            "hello AND",
            "{x}",
            "'",
            "\\",
            "NOT",
        ] {
            let search = crate::search::check(&Limits::default(), query, None, None, None, None);
            if let Ok(search) = search {
                super::search(&mut conn, &a.id, &search)
                    .await
                    .unwrap_or_else(|error| panic!("{query:?}: {error:#}"));
            }
        }
        assert_eq!(
            found(&mut conn, &a, "\"hello\"").await,
            vec![odd.message.id.clone()]
        );
        assert_eq!(
            found(&mut conn, &a, "star*").await,
            vec![odd.message.id.clone()]
        );
        assert_eq!(
            found(&mut conn, &a, "NEAR").await,
            vec![odd.message.id.clone()]
        );
        assert_eq!(found(&mut conn, &a, "-dash c:d").await, [odd.message.id]);
    }

    #[sqlx::test]
    async fn a_search_never_finds_a_private_message_for_an_outsider_but_does_for_its_group(
        pool: SqlitePool,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b, c) = (
            member(&pool, "a").await,
            member(&pool, "b").await,
            member(&pool, "c").await,
        );
        let secret = sent(
            &mut conn,
            &a,
            &private(&a, &[&b], "the passphrase is swordfish", &[]),
        )
        .await
        .message;
        let answer = sent(&mut conn, &b, &reply(&b, &secret.id, "swordfish noted"))
            .await
            .message;
        let open = sent(&mut conn, &a, &draft("swordfish is public too", None, &[]))
            .await
            .message;

        assert_eq!(
            found(&mut conn, &c, "swordfish").await,
            vec![open.id.clone()]
        );
        let group = [open.id.clone(), answer.id.clone(), secret.id.clone()];
        for member in [&a, &b] {
            let mut ids = found(&mut conn, member, "swordfish").await;
            ids.sort();
            let mut expected = group.clone();
            expected.sort();
            assert_eq!(ids, expected);
        }
    }

    #[sqlx::test]
    async fn each_filter_narrows_a_search(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let (a, b) = (member(&pool, "a").await, member(&pool, "b").await);
        let at = |instant: &str| Clock::frozen(instant).now();
        let old = send(
            &mut conn,
            at("2026-12-10T10:00:00Z"),
            &a,
            &draft("report old", None, &["x", "y"]),
        )
        .await
        .unwrap()
        .message;
        let middle = send(
            &mut conn,
            at("2026-12-15T10:00:00.250Z"),
            &b,
            &draft("report middle", None, &["x"]),
        )
        .await
        .unwrap()
        .message;
        let new = send(
            &mut conn,
            at("2026-12-17T10:00:00Z"),
            &a,
            &draft("report new", None, &["y"]),
        )
        .await
        .unwrap()
        .message;
        let run = async |conn: &mut SqliteConnection, tags: &[&str], from, since| {
            let tags = Some(tags.iter().map(|&tag| tag.to_owned()).collect());
            let search =
                crate::search::check(&Limits::default(), "report", tags, from, since, None)
                    .unwrap();
            let messages = super::search(conn, &a.id, &search).await.unwrap();
            messages
                .into_iter()
                .map(|message| message.id)
                .collect::<Vec<_>>()
        };

        let all = [new.id.clone(), middle.id.clone(), old.id.clone()];
        assert_eq!(run(&mut conn, &[], None, None).await, all);
        assert_eq!(
            run(&mut conn, &["x"], None, None).await,
            [middle.id.clone(), old.id.clone()]
        );
        assert_eq!(
            run(&mut conn, &["x", "y"], None, None).await,
            vec![old.id.clone()]
        );
        assert_eq!(
            run(&mut conn, &["z"], None, None).await,
            Vec::<String>::new()
        );
        assert_eq!(
            run(&mut conn, &[], Some(&b.id), None).await,
            vec![middle.id.clone()]
        );
        assert_eq!(
            run(&mut conn, &[], Some(&a.id), None).await,
            [new.id.clone(), old.id.clone()]
        );
        // `since` is inclusive, and compares instants, not text: the middle message's `.250Z`
        // sorts before `Z` as text but after a whole second.
        let since = Some("2026-12-15T10:00:00Z");
        assert_eq!(
            run(&mut conn, &[], None, since).await,
            [new.id.clone(), middle.id.clone()]
        );
        let since = Some("2026-12-15T10:00:00.251Z");
        assert_eq!(run(&mut conn, &[], None, since).await, vec![new.id.clone()]);
        // An offset is the same instant: 12:00 at +02:00 is 10:00Z.
        let since = Some("2026-12-17T12:00:00+02:00");
        assert_eq!(run(&mut conn, &[], None, since).await, vec![new.id.clone()]);
        // All of them together.
        let since = Some("2026-12-11T00:00:00Z");
        assert_eq!(
            run(&mut conn, &["y"], Some(&a.id), since).await,
            vec![new.id.clone()]
        );
    }

    #[sqlx::test]
    async fn a_search_returns_at_most_its_limit_and_never_more_than_100(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let a = member(&pool, "a").await;
        for n in 0..101 {
            sent(&mut conn, &a, &draft(&format!("bulk {n}"), None, &[])).await;
        }
        let count = async |conn: &mut SqliteConnection, limit| {
            let search =
                crate::search::check(&Limits::default(), "bulk", None, None, None, limit).unwrap();
            super::search(conn, &a.id, &search).await.unwrap().len()
        };

        assert_eq!(count(&mut conn, None).await, 20);
        assert_eq!(count(&mut conn, Some(3)).await, 3);
        assert_eq!(count(&mut conn, Some(100)).await, 100);
        assert_eq!(count(&mut conn, Some(5000)).await, 100);
    }
}
