//! Members: who may use the board. The domain type and its repository.
//!
//! Repositories run on the connection or transaction they are given and never read the clock; the
//! caller says what time it is.

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use jiff_sqlx::ToSqlx;
use serde::Serialize;
use sqlx::{Connection as _, SqliteConnection};

use crate::credential::{self, Token};

/// The longest a member's name may be, in characters.
pub(crate) const NAME_CHARS: usize = 64;

/// How many times a new member is tried with fresh random values before giving up. A collision
/// of six characters is rare; this many in a row means the generator is broken.
const ATTEMPTS: usize = 8;

/// A member, as `member list` shows it. The token and its hash are not part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Member {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) authority: bool,
    pub(crate) created_at: Timestamp,
    pub(crate) last_seen: Option<Timestamp>,
}

/// Why a name was refused.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NameError {
    #[error("the name can't be empty")]
    Empty,
    #[error("the name is {chars} characters; the most is {NAME_CHARS}")]
    TooLong { chars: usize },
}

/// A name someone gave, checked: not empty, at most [`NAME_CHARS`] characters.
pub(crate) fn check_name(name: &str) -> Result<&str, NameError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    let chars = name.chars().count();
    if chars > NAME_CHARS {
        return Err(NameError::TooLong { chars });
    }
    Ok(name)
}

/// Adds a member with a fresh id and token, and returns both. The token is not recoverable
/// afterwards: only its hash is stored.
pub(crate) async fn add(
    conn: &mut SqliteConnection,
    now: Timestamp,
    name: Option<&str>,
    authority: bool,
) -> Result<(Member, Token)> {
    add_with(conn, now, name, authority, credential::new_id).await
}

/// [`add`] with the id generator given, so a test can force a collision.
async fn add_with(
    conn: &mut SqliteConnection,
    now: Timestamp,
    name: Option<&str>,
    authority: bool,
    mut new_id: impl FnMut() -> Result<String>,
) -> Result<(Member, Token)> {
    let name = name.map(check_name).transpose()?;
    for _ in 0..ATTEMPTS {
        let id = new_id()?;
        if is_taken(conn, &id).await? {
            continue;
        }
        let token = Token::generate()?;
        let hash = token.hash();
        let inserted = sqlx::query!(
            r#"insert into "member" ("id", "name", "token_hash", "authority", "created_at")
               values ($1, $2, $3, $4, $5)"#,
            id,
            name,
            &hash[..],
            authority,
            now.to_sqlx(),
        )
        .execute(&mut *conn)
        .await;
        match inserted {
            Ok(_) => {
                let member = Member {
                    id,
                    name: name.map(str::to_owned),
                    authority,
                    created_at: now,
                    last_seen: None,
                };
                return Ok((member, token));
            }
            // The id, or (never in practice) the token hash, was taken: draw again.
            Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {}
            Err(error) => return Err(error).context("adding the member"),
        }
    }
    bail!("couldn't find an unused id after {ATTEMPTS} tries")
}

/// Whether `id` was ever someone's: a member's, a removed member's, or the author of a message.
async fn is_taken(conn: &mut SqliteConnection, id: &str) -> Result<bool> {
    sqlx::query_scalar!(
        r#"select exists (select 1 from "member" where "id" = $1)
               or exists (select 1 from "retired_member_id" where "id" = $1)
               or exists (select 1 from "message" where "author_id" = $1) as "taken!: bool""#,
        id
    )
    .fetch_one(conn)
    .await
    .context("checking the id")
}

/// Every member, oldest first. Ordered by the instant, not the stored text, whose fractional
/// digits vary in length.
pub(crate) async fn list(conn: &mut SqliteConnection) -> Result<Vec<Member>> {
    let rows = sqlx::query!(
        r#"select "id", "name", "authority", "created_at", "last_seen"
           from "member" order by unixepoch("created_at", 'subsec'), "id""#
    )
    .fetch_all(conn)
    .await
    .context("listing the members")?;
    Ok(rows
        .into_iter()
        .map(|row| Member {
            id: row.id,
            name: row.name,
            authority: row.authority,
            created_at: row.created_at.into(),
            last_seen: row.last_seen.map(Into::into),
        })
        .collect())
}

/// Removes a member and retires its id, so no later member is given it; whether there was one.
/// Its messages stay, without its name.
pub(crate) async fn remove(conn: &mut SqliteConnection, now: Timestamp, id: &str) -> Result<bool> {
    retire(conn, now, id, false).await
}

/// [`remove`] for a member that signs out itself: its messages keep its name.
pub(crate) async fn leave(conn: &mut SqliteConnection, now: Timestamp, id: &str) -> Result<bool> {
    retire(conn, now, id, true).await
}

async fn retire(
    conn: &mut SqliteConnection,
    now: Timestamp,
    id: &str,
    keep_name: bool,
) -> Result<bool> {
    let mut tx = conn
        .begin_with("begin immediate")
        .await
        .context("removing the member")?;
    sqlx::query!(
        r#"insert into "retired_member_id" ("id", "retired_at", "name")
           select "id", $2, case when $3 then "name" end from "member" where "id" = $1"#,
        id,
        now.to_sqlx(),
        keep_name,
    )
    .execute(&mut *tx)
    .await
    .context("retiring the id")?;
    let done = sqlx::query!(r#"delete from "member" where "id" = $1"#, id)
        .execute(&mut *tx)
        .await
        .context("removing the member")?;
    tx.commit().await.context("removing the member")?;
    Ok(done.rows_affected() > 0)
}

/// Replaces a member's token with a new one, which stops the old one working. `None` when there
/// is no such member.
pub(crate) async fn rotate_token(conn: &mut SqliteConnection, id: &str) -> Result<Option<Token>> {
    for _ in 0..ATTEMPTS {
        let token = Token::generate()?;
        let hash = token.hash();
        let updated = sqlx::query!(
            r#"update "member" set "token_hash" = $2 where "id" = $1"#,
            id,
            &hash[..],
        )
        .execute(&mut *conn)
        .await;
        match updated {
            Ok(done) => return Ok((done.rows_affected() > 0).then_some(token)),
            Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {}
            Err(error) => return Err(error).context("issuing the token"),
        }
    }
    bail!("couldn't find an unused token after {ATTEMPTS} tries")
}

/// Turns a member's authority on or off; whether there was such a member.
pub(crate) async fn set_authority(
    conn: &mut SqliteConnection,
    id: &str,
    authority: bool,
) -> Result<bool> {
    let done = sqlx::query!(
        r#"update "member" set "authority" = $2 where "id" = $1"#,
        id,
        authority,
    )
    .execute(conn)
    .await
    .context("changing the authority")?;
    Ok(done.rows_affected() > 0)
}

/// One member, or `None` when there is no such member.
pub(crate) async fn get(conn: &mut SqliteConnection, id: &str) -> Result<Option<Member>> {
    let row = sqlx::query!(
        r#"select "id", "name", "authority", "created_at", "last_seen"
           from "member" where "id" = $1"#,
        id
    )
    .fetch_optional(conn)
    .await
    .context("reading the member")?;
    Ok(row.map(|row| Member {
        id: row.id,
        name: row.name,
        authority: row.authority,
        created_at: row.created_at.into(),
        last_seen: row.last_seen.map(Into::into),
    }))
}

/// Records that the member was seen at `now`; whether there was such a member.
pub(crate) async fn touch(conn: &mut SqliteConnection, id: &str, now: Timestamp) -> Result<bool> {
    let done = sqlx::query!(
        r#"update "member" set "last_seen" = $2 where "id" = $1"#,
        id,
        now.to_sqlx(),
    )
    .execute(conn)
    .await
    .context("recording the visit")?;
    Ok(done.rows_affected() > 0)
}

/// Gives a member a new name, already checked with [`check_name`]; whether there was such a
/// member.
pub(crate) async fn set_name(conn: &mut SqliteConnection, id: &str, name: &str) -> Result<bool> {
    let done = sqlx::query!(
        r#"update "member" set "name" = $2 where "id" = $1"#,
        id,
        name
    )
    .execute(conn)
    .await
    .context("changing the name")?;
    Ok(done.rows_affected() > 0)
}

/// The id of the member a presented token belongs to, by hashing it and looking the hash up.
pub(crate) async fn id_for_token(
    conn: &mut SqliteConnection,
    token: &Token,
) -> Result<Option<String>> {
    let hash = token.hash();
    sqlx::query_scalar!(
        r#"select "id" from "member" where "token_hash" = $1"#,
        &hash[..]
    )
    .fetch_optional(conn)
    .await
    .context("looking the token up")
}

#[cfg(test)]
mod tests {
    use jiff_sqlx::ToSqlx as _;
    use sqlx::SqlitePool;

    use super::{
        Member, NAME_CHARS, add, add_with, check_name, get, id_for_token, leave, list, remove,
        rotate_token, set_authority, set_name, touch,
    };
    use crate::clock::Clock;
    use crate::credential::Token;

    #[test]
    fn a_name_of_65_characters_is_refused_and_64_is_kept() {
        assert!(check_name(&"é".repeat(NAME_CHARS)).is_ok());
        assert!(check_name(&"é".repeat(NAME_CHARS + 1)).is_err());
        assert!(check_name("  ").is_err());
        assert_eq!(check_name("  CI ").unwrap(), "CI");
    }

    #[sqlx::test]
    async fn the_token_shown_at_creation_finds_the_member_and_nothing_else_does(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        let (member, token) = add(&mut conn, now, Some("CI"), false).await.unwrap();
        let other = Token::generate().unwrap();

        assert_eq!(
            id_for_token(&mut conn, &token).await.unwrap(),
            Some(member.id)
        );
        assert_eq!(id_for_token(&mut conn, &other).await.unwrap(), None);
    }

    #[sqlx::test]
    async fn a_new_token_revokes_the_old_one(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        let (member, old) = add(&mut conn, now, None, false).await.unwrap();

        let new = rotate_token(&mut conn, &member.id).await.unwrap().unwrap();

        assert_eq!(id_for_token(&mut conn, &old).await.unwrap(), None);
        assert_eq!(
            id_for_token(&mut conn, &new).await.unwrap(),
            Some(member.id)
        );
    }

    #[sqlx::test]
    async fn a_removed_members_token_stops_working(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        let (member, token) = add(&mut conn, now, None, false).await.unwrap();

        assert!(remove(&mut conn, now, &member.id).await.unwrap());

        assert_eq!(id_for_token(&mut conn, &token).await.unwrap(), None);
        assert!(!remove(&mut conn, now, &member.id).await.unwrap());
    }

    #[sqlx::test]
    async fn a_token_or_authority_change_for_an_unknown_id_changes_nothing(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        assert!(rotate_token(&mut conn, "m_000000").await.unwrap().is_none());
        assert!(!set_authority(&mut conn, "m_000000", true).await.unwrap());
    }

    #[sqlx::test]
    async fn the_list_has_the_stored_times_and_authority_and_no_secret(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let now = Clock::frozen("2026-12-17T10:00:00.123Z").now();
        let (member, _) = add(&mut conn, now, Some("Claude Code, billing"), true)
            .await
            .unwrap();
        assert!(set_authority(&mut conn, &member.id, false).await.unwrap());

        let members = list(&mut conn).await.unwrap();

        let expected = Member {
            authority: false,
            ..member
        };
        assert_eq!(members, vec![expected]);
        assert_eq!(members[0].created_at, now);
    }

    #[sqlx::test]
    async fn a_member_is_read_back_seen_and_renamed_by_its_id(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let created = Clock::frozen("2026-12-17T10:00:00Z").now();
        let seen = Clock::frozen("2026-12-17T10:05:00.5Z").now();
        let (member, _) = add(&mut conn, created, None, true).await.unwrap();
        assert_eq!(
            get(&mut conn, &member.id).await.unwrap(),
            Some(member.clone())
        );

        assert!(touch(&mut conn, &member.id, seen).await.unwrap());
        assert!(set_name(&mut conn, &member.id, "Codex").await.unwrap());

        let read = get(&mut conn, &member.id).await.unwrap().unwrap();
        assert_eq!(read.last_seen, Some(seen));
        assert_eq!(read.name.as_deref(), Some("Codex"));
        assert!(read.authority);
    }

    #[sqlx::test]
    async fn an_unknown_id_is_not_found_seen_or_renamed(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        assert_eq!(get(&mut conn, "m_000000").await.unwrap(), None);
        assert!(!touch(&mut conn, "m_000000", now).await.unwrap());
        assert!(!set_name(&mut conn, "m_000000", "x").await.unwrap());
    }

    #[sqlx::test]
    async fn members_list_in_creation_order_whatever_the_fraction_digits(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        // Compared as text, "00.5Z" sorts before "00Z" ('.' is below 'Z') though it is later.
        let first = Clock::frozen("2026-12-17T10:00:00Z").now();
        let second = Clock::frozen("2026-12-17T10:00:00.5Z").now();
        let third = Clock::frozen("2026-12-17T10:00:00.75Z").now();
        let (a, _) = add(&mut conn, third, None, false).await.unwrap();
        let (b, _) = add(&mut conn, first, None, false).await.unwrap();
        let (c, _) = add(&mut conn, second, None, false).await.unwrap();

        let ids: Vec<_> = list(&mut conn)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();

        assert_eq!(ids, [b.id, c.id, a.id]);
    }

    #[sqlx::test]
    async fn only_a_member_that_left_keeps_its_name(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        let (left, _) = add(&mut conn, now, Some("left"), false).await.unwrap();
        let (removed, _) = add(&mut conn, now, Some("removed"), false).await.unwrap();

        assert!(leave(&mut conn, now, &left.id).await.unwrap());
        assert!(remove(&mut conn, now, &removed.id).await.unwrap());
        assert!(!leave(&mut conn, now, &left.id).await.unwrap());

        let names = sqlx::query_scalar!(r#"select "name" from "member_name""#)
            .fetch_all(&mut *conn)
            .await
            .unwrap();
        assert_eq!(names, [Some("left".to_owned())]);
        assert_eq!(list(&mut conn).await.unwrap(), []);
    }

    #[sqlx::test]
    async fn a_new_member_never_gets_a_removed_members_id(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        let (gone, _) = add(&mut conn, now, None, false).await.unwrap();
        assert!(remove(&mut conn, now, &gone.id).await.unwrap());

        // A generator that offers the removed id first, then a fresh one.
        let mut offers = vec!["m_zzzzzz".to_owned(), gone.id.clone()];
        let (new, _) = add_with(&mut conn, now, None, false, || {
            Ok(offers.pop().expect("an id is left"))
        })
        .await
        .unwrap();

        assert_eq!(new.id, "m_zzzzzz");
        assert_ne!(new.id, gone.id);
    }

    #[sqlx::test]
    async fn a_new_member_never_gets_the_id_of_a_removed_author_of_messages(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let now = Clock::frozen("2026-12-17T10:00:00Z").now();
        // As if the retired list were lost: only the message remembers the author.
        sqlx::query!(
            r#"insert into "message" ("id", "author_id", "short", "sent_at")
               values ('msg_0000000000', 'm_aaaaaa', 's', $1)"#,
            now.to_sqlx()
        )
        .execute(&mut *conn)
        .await
        .unwrap();

        let mut offers = vec!["m_bbbbbb".to_owned(), "m_aaaaaa".to_owned()];
        let (new, _) = add_with(&mut conn, now, None, false, || {
            Ok(offers.pop().expect("an id is left"))
        })
        .await
        .unwrap();

        assert_eq!(new.id, "m_bbbbbb");
    }
}
