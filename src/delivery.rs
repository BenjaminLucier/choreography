//! Delivery: the messages that are for a member, what it did with them, and the `inbox` every
//! tool result carries (spec section 5). The repository.
//!
//! A `delivery` row is made when a message is sent, for each member it is for. It is pending until
//! the member acknowledges it, or replies to it. It is *seen* when it was first carried in one of
//! the member's responses or returned by its `read`, which is what makes `inbox` carry a message
//! once.

use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result};
use jiff::Timestamp;
use jiff_sqlx::ToSqlx;
use serde::Serialize;
use sqlx::SqliteConnection;

use crate::message::{Author, CheckError};

/// A message in the inbox: who and what, no more (spec section 7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Brief {
    pub(crate) id: String,
    pub(crate) from: Author,
    pub(crate) short: String,
}

/// What every tool result carries (spec section 5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Inbox {
    /// Messages for you that no earlier response carried and `read` hasn't returned, oldest
    /// first, at most the page size; the rest come in the next responses.
    pub(crate) new: Vec<Brief>,
    /// How many messages for you are still pending.
    pub(crate) pending: i64,
    /// For each followed tag with any, how many public messages arrived since your last `read`.
    /// A message with two followed tags counts under both; one that is for you is not counted.
    pub(crate) following: std::collections::BTreeMap<String, i64>,
}

/// How far a message got with one recipient (spec section 5), furthest last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "ReceiptState"))]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    /// Stored and visible to them.
    Delivered,
    /// Carried in one of their responses, or returned by their `read`.
    Seen,
    /// They acknowledged it.
    Acknowledged,
    /// They replied in its thread.
    Replied,
}

/// What became of a message for one recipient: the furthest state it reached, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Receipt {
    pub(crate) member: Author,
    pub(crate) state: State,
    /// The emoji they acknowledged with, if any; kept once they have replied too.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) emoji: Option<String>,
    /// When the message reached that state.
    #[cfg_attr(test, ts(type = "string"))]
    pub(crate) at: Timestamp,
}

/// The receipts on the messages among `ids` that `author_id` wrote, by message id: one per member
/// the message was for, in the order of their ids. A message of someone else's has none, and
/// neither has a message that was for nobody (an empty list).
pub(crate) async fn receipts(
    conn: &mut SqliteConnection,
    author_id: &str,
    ids: &[String],
) -> Result<HashMap<String, Vec<Receipt>>> {
    receipts_of(conn, Some(author_id), ids).await
}

/// The same receipts, for the operator console, which sees every message: with no author given,
/// the messages among `ids` whoever wrote them. The rule for how far a message got is this
/// function's alone, so the console and an author's `read` can't disagree.
pub(crate) async fn receipts_of(
    conn: &mut SqliteConnection,
    author_id: Option<&str>,
    ids: &[String],
) -> Result<HashMap<String, Vec<Receipt>>> {
    let ids_json = serde_json::to_string(ids).context("writing the ids")?;
    let rows = sqlx::query!(
        r#"select m."id", d."member_id", r."name", m."sent_at" as "sent_at: jiff_sqlx::Timestamp",
                  d."seen_at" as "seen_at: jiff_sqlx::Timestamp",
                  d."acknowledged_at" as "acknowledged_at: jiff_sqlx::Timestamp",
                  d."emoji",
                  (select x."sent_at" from "message" x
                   where x."thread_id" = m."thread_id" and x."author_id" = d."member_id"
                     and x."seq" > m."seq"
                   order by x."seq" limit 1) as "replied_at?: jiff_sqlx::Timestamp"
           from "message" m
           join "delivery" d on d."message_seq" = m."seq"
           left join "member" r on r."id" = d."member_id"
           where ($1 is null or m."author_id" = $1) and m."id" in (select "value" from json_each($2))
           order by m."id", d."member_id""#,
        author_id,
        ids_json
    )
    .fetch_all(conn)
    .await
    .context("reading the receipts")?;
    let mut by_message: HashMap<String, Vec<Receipt>> = HashMap::new();
    for row in rows {
        let (state, at) = if let Some(at) = row.replied_at {
            (State::Replied, at)
        } else if let Some(at) = row.acknowledged_at {
            (State::Acknowledged, at)
        } else if let Some(at) = row.seen_at {
            (State::Seen, at)
        } else {
            (State::Delivered, row.sent_at)
        };
        by_message.entry(row.id).or_default().push(Receipt {
            member: Author {
                id: row.member_id,
                name: row.name,
            },
            state,
            emoji: row.emoji,
            at: at.into(),
        });
    }
    Ok(by_message)
}

/// One member's acknowledgement of a message, as the operator console shows it inline.
#[cfg(feature = "web")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct Acknowledgement {
    pub(crate) member: Author,
    /// The emoji they gave, if any. A reply acknowledges what it answers with none.
    pub(crate) emoji: Option<String>,
    #[cfg_attr(test, ts(type = "string"))]
    pub(crate) at: Timestamp,
}

/// Who acknowledged each message of the thread `thread_id`, by message id: in the order they did.
#[cfg(feature = "web")]
pub(crate) async fn thread_acknowledgements(
    conn: &mut SqliteConnection,
    thread_id: &str,
) -> Result<HashMap<String, Vec<Acknowledgement>>> {
    let rows = sqlx::query!(
        r#"select m."id", d."member_id", r."name",
                  d."acknowledged_at" as "acknowledged_at!: jiff_sqlx::Timestamp", d."emoji"
           from "delivery" d
           join "message" m on m."seq" = d."message_seq"
           left join "member" r on r."id" = d."member_id"
           where m."thread_id" = $1 and d."acknowledged_at" is not null
           order by m."seq", unixepoch(d."acknowledged_at", 'subsec'), d."member_id""#,
        thread_id
    )
    .fetch_all(conn)
    .await
    .context("reading the acknowledgements")?;
    let mut by_message: HashMap<String, Vec<Acknowledgement>> = HashMap::new();
    for row in rows {
        by_message.entry(row.id).or_default().push(Acknowledgement {
            member: Author {
                id: row.member_id,
                name: row.name,
            },
            emoji: row.emoji,
            at: row.acknowledged_at.into(),
        });
    }
    Ok(by_message)
}

/// Why an acknowledgement was refused.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AckError {
    /// A message that doesn't exist or the member can't see.
    #[error("{0} does not exist or is not visible to you")]
    NotVisible(String),
    /// A message the member can see that isn't for it.
    #[error("{0} is not for you, so there is nothing to acknowledge")]
    NotForYou(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

/// An emoji checked: one emoji and nothing else, such as 👀 ✅ 🙅, a flag, a skin-toned or a
/// family emoji (which is several characters but one grapheme), kept in its fully qualified form,
/// so `🐿` and `🐿️` are the same. Surrounding whitespace is dropped. Any other text is refused:
/// words are a reply.
///
/// What counts is Unicode's list of emoji (the `emojis` crate), so a single letter, a digit
/// without its keycap, two emoji together and an emoji with text are all refused.
pub(crate) fn check_emoji(emoji: &str) -> Result<&'static str, CheckError> {
    emojis::get(emoji.trim())
        .map(emojis::Emoji::as_str)
        .ok_or_else(|| {
            CheckError::Invalid(
                "emoji must be one emoji, such as 👀 ✅ 🙅; to say anything in words, reply instead"
                    .to_owned(),
            )
        })
}

/// Makes the message `message_seq` pending for each of `members`, who must be members: an id that
/// belongs to nobody is skipped. Run it in the transaction that stores the message.
pub(crate) async fn create(
    conn: &mut SqliteConnection,
    message_seq: i64,
    members: &BTreeSet<String>,
) -> Result<()> {
    let members_json = serde_json::to_string(members).context("writing the members")?;
    sqlx::query!(
        r#"insert into "delivery" ("message_seq", "member_id")
           select $1, mem."id" from "member" mem
           where mem."id" in (select "value" from json_each($2))"#,
        message_seq,
        members_json
    )
    .execute(conn)
    .await
    .context("saving who the message is for")?;
    Ok(())
}

/// A reply acknowledges the message it answers for the replier, when that is pending for it, with
/// no emoji.
pub(crate) async fn acknowledge_reply(
    conn: &mut SqliteConnection,
    now: Timestamp,
    member_id: &str,
    answered_id: &str,
) -> Result<()> {
    sqlx::query!(
        r#"update "delivery"
           set "acknowledged_at" = $3, "seen_at" = coalesce("seen_at", $3)
           where "member_id" = $1 and "acknowledged_at" is null
             and "message_seq" = (select "seq" from "message" where "id" = $2)"#,
        member_id,
        answered_id,
        now.to_sqlx(),
    )
    .execute(conn)
    .await
    .context("acknowledging the message answered")?;
    Ok(())
}

/// Acknowledges messages for `member_id`, with `emoji` (already checked) or none. Acknowledging
/// again replaces the emoji. Nothing changes unless every id is a message the member can see and
/// that is for it: run it in a transaction, and the first refusal is the error.
pub(crate) async fn acknowledge(
    conn: &mut SqliteConnection,
    now: Timestamp,
    member_id: &str,
    ids: &[String],
    emoji: Option<&str>,
) -> Result<(), AckError> {
    let ids_json = serde_json::to_string(ids).context("writing the ids")?;
    let known = sqlx::query!(
        r#"select m."id", d."member_id" is not null as "for_you!: bool"
           from "message" m
           join "message_visible" v on v."message_seq" = m."seq" and v."member_id" = $1
           left join "delivery" d on d."message_seq" = m."seq" and d."member_id" = $1
           where m."id" in (select "value" from json_each($2))"#,
        member_id,
        ids_json
    )
    .fetch_all(&mut *conn)
    .await
    .context("looking for the messages")?;
    for id in ids {
        match known.iter().find(|row| &row.id == id) {
            None => return Err(AckError::NotVisible(id.clone())),
            Some(row) if !row.for_you => return Err(AckError::NotForYou(id.clone())),
            Some(_) => {}
        }
    }
    sqlx::query!(
        r#"update "delivery"
           set "acknowledged_at" = coalesce("acknowledged_at", $3),
               "seen_at" = coalesce("seen_at", $3),
               "emoji" = $4
           where "member_id" = $1
             and "message_seq" in (select "seq" from "message"
                                   where "id" in (select "value" from json_each($2)))"#,
        member_id,
        ids_json,
        now.to_sqlx(),
        emoji,
    )
    .execute(conn)
    .await
    .context("acknowledging")?;
    Ok(())
}

/// Marks everything pending for `member_id` as seen: `read` has just returned it.
pub(crate) async fn mark_pending_seen(
    conn: &mut SqliteConnection,
    now: Timestamp,
    member_id: &str,
) -> Result<()> {
    sqlx::query!(
        r#"update "delivery" set "seen_at" = $2
           where "member_id" = $1 and "acknowledged_at" is null and "seen_at" is null"#,
        member_id,
        now.to_sqlx(),
    )
    .execute(conn)
    .await
    .context("marking the pending messages seen")?;
    Ok(())
}

/// Marks the messages with these ids that are for `member_id` as seen: `read(ids)` has just
/// returned them.
pub(crate) async fn mark_seen(
    conn: &mut SqliteConnection,
    now: Timestamp,
    member_id: &str,
    ids: &[String],
) -> Result<()> {
    let ids_json = serde_json::to_string(ids).context("writing the ids")?;
    sqlx::query!(
        r#"update "delivery" set "seen_at" = $3
           where "member_id" = $1 and "seen_at" is null
             and "message_seq" in (select "seq" from "message"
                                   where "id" in (select "value" from json_each($2)))"#,
        member_id,
        ids_json,
        now.to_sqlx(),
    )
    .execute(conn)
    .await
    .context("marking the messages seen")?;
    Ok(())
}

/// The inbox for `member_id`: up to `most` messages for it not carried before, which this marks
/// as seen at `now`, how many are pending, and how many new public messages each followed tag
/// has. Run it in a transaction that took the write lock first (`begin immediate`), so a message
/// is carried by exactly one response.
pub(crate) async fn inbox(
    conn: &mut SqliteConnection,
    now: Timestamp,
    member_id: &str,
    most: i64,
) -> Result<Inbox> {
    let unseen = sqlx::query!(
        r#"select d."message_seq", m."id", m."author_id", a."name" as "author_name", m."short"
           from "delivery" d
           join "message" m on m."seq" = d."message_seq"
           left join "member_name" a on a."id" = m."author_id"
           where d."member_id" = $1 and d."seen_at" is null
           order by d."message_seq" limit $2"#,
        member_id,
        most
    )
    .fetch_all(&mut *conn)
    .await
    .context("reading what is new")?;
    if !unseen.is_empty() {
        let seqs: Vec<i64> = unseen.iter().map(|row| row.message_seq).collect();
        let seqs_json = serde_json::to_string(&seqs).context("writing the messages")?;
        sqlx::query!(
            r#"update "delivery" set "seen_at" = $3
               where "member_id" = $1
                 and "message_seq" in (select "value" from json_each($2))"#,
            member_id,
            seqs_json,
            now.to_sqlx(),
        )
        .execute(&mut *conn)
        .await
        .context("marking what is new seen")?;
    }
    let pending = pending_count(&mut *conn, member_id).await?;
    let following = following_counts(conn, member_id).await?;
    Ok(Inbox {
        new: unseen
            .into_iter()
            .map(|row| Brief {
                id: row.id,
                from: Author {
                    id: row.author_id,
                    name: row.author_name,
                },
                short: row.short,
            })
            .collect(),
        pending,
        following,
    })
}

/// How many messages for `member_id` are still pending: the `inbox`'s `pending`.
pub(crate) async fn pending_count(conn: &mut SqliteConnection, member_id: &str) -> Result<i64> {
    sqlx::query_scalar!(
        r#"select count(*) as "pending!: i64" from "delivery"
           where "member_id" = $1 and "acknowledged_at" is null"#,
        member_id
    )
    .fetch_one(conn)
    .await
    .context("counting the pending messages")
}

/// For each tag `member_id` follows with any, how many public messages arrived since its last
/// `read`: the `inbox`'s `following`.
pub(crate) async fn following_counts(
    conn: &mut SqliteConnection,
    member_id: &str,
) -> Result<std::collections::BTreeMap<String, i64>> {
    let counts = sqlx::query!(
        r#"select t."tag", count(*) as "count!: i64"
           from "message_tag" t
           join "member_follow" f on f."tag" = t."tag" and f."member_id" = $1
           join "message" m on m."seq" = t."message_seq"
           where t."message_seq" > (select "following_cursor" from "member" where "id" = $1)
             and m."group_id" is null and m."author_id" <> $1
             and not exists (select 1 from "delivery" d
                             where d."message_seq" = m."seq" and d."member_id" = $1)
           group by t."tag""#,
        member_id
    )
    .fetch_all(conn)
    .await
    .context("counting what is new in the followed tags")?;
    Ok(counts.into_iter().map(|row| (row.tag, row.count)).collect())
}

/// How many messages for `member_id` no response has carried yet: what its next response's
/// `inbox.new` will hold (up to the page size). Unlike [`inbox`] it marks nothing seen, so the
/// operator console can look without changing what the member is told.
#[cfg(feature = "web")]
pub(crate) async fn unseen_count(conn: &mut SqliteConnection, member_id: &str) -> Result<i64> {
    sqlx::query_scalar!(
        r#"select count(*) as "unseen!: i64" from "delivery"
           where "member_id" = $1 and "seen_at" is null"#,
        member_id
    )
    .fetch_one(conn)
    .await
    .context("counting the messages not carried yet")
}

#[cfg(test)]
mod tests {
    use super::check_emoji;

    #[test]
    fn one_emoji_is_accepted_whatever_it_is_made_of() {
        for emoji in ["👀", "✅", "🙅", "👍🏽", "🇸🇪", "👨‍👩‍👧", "1️⃣", "❤️", " 👀 "]
        {
            assert!(check_emoji(emoji).is_ok(), "{emoji:?}");
        }
    }

    #[test]
    fn the_unqualified_and_fully_qualified_forms_are_the_same_emoji() {
        assert_eq!(check_emoji("\u{1f43f}").unwrap(), "\u{1f43f}\u{fe0f}");
        assert_eq!(
            check_emoji("\u{1f43f}\u{fe0f}").unwrap(),
            "\u{1f43f}\u{fe0f}"
        );
    }

    #[test]
    fn anything_but_one_emoji_is_invalid() {
        for text in [
            "",
            " ",
            "a",
            "1",
            "#",
            "ok",
            "👀👀",
            "👀 ok",
            "ok 👀",
            "👀\n✅",
            "👀x",
            "\u{200d}",
            "\u{fe0f}",
            "👍🏽👍🏽",
        ] {
            let error = check_emoji(text).unwrap_err();
            assert!(
                matches!(error, crate::message::CheckError::Invalid(_)),
                "{text:?}"
            );
        }
    }
}
