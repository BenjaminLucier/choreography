//! The `member` commands, through the binary, against a database in a temporary directory.

use std::path::Path;

use assert_cmd::assert::OutputAssertExt;
use predicates::str::contains;
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, SqliteConnection};

mod common;

use common::{choreography, default_db};

/// What `member add` or `member token` printed: the id and the token.
struct Issued {
    id: String,
    token: String,
}

/// Runs `choreography args...` in `dir` and returns its stdout, failing the test if it fails.
fn stdout(dir: &Path, args: &[&str]) -> String {
    let output = choreography(dir).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn add(dir: &Path, args: &[&str]) -> Issued {
    let json = stdout(dir, &[&["member", "add", "--json"], args].concat());
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    Issued {
        id: value["id"].as_str().unwrap().to_owned(),
        token: value["token"].as_str().unwrap().to_owned(),
    }
}

/// The hashes the database holds, by member id, read through a read-only connection.
async fn stored_hashes(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut conn: SqliteConnection = SqliteConnectOptions::new()
        .filename(default_db(dir))
        .read_only(true)
        .connect()
        .await
        .unwrap();
    sqlx::query!(r#"select "id", "token_hash" from "member" order by "id""#)
        .fetch_all(&mut conn)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.id, row.token_hash))
        .collect()
}

fn sha256(text: &str) -> Vec<u8> {
    Sha256::digest(text.as_bytes()).to_vec()
}

#[test]
fn member_add_prints_an_id_and_a_token_and_says_the_token_is_shown_once() {
    let dir = tempfile::tempdir().unwrap();
    let output = choreography(dir.path())
        .args(["member", "add", "--name", "Claude Code, billing"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let printed = String::from_utf8(output.stdout).unwrap();
    let words: Vec<&str> = printed.split_whitespace().collect();
    let [_, id, _, token] = words[..] else {
        panic!("expected an id and a token in:\n{printed}");
    };
    assert!(id.starts_with("m_") && id.len() == 8, "{id}");
    assert!(
        token.starts_with("chg_") && token.len() == 4 + 52,
        "{token}"
    );
    let note = String::from_utf8(output.stderr).unwrap();
    assert!(note.contains("shown only this once"), "{note}");
}

#[tokio::test]
async fn the_token_is_never_shown_again_and_the_database_holds_only_its_hash() {
    let dir = tempfile::tempdir().unwrap();
    let issued = add(dir.path(), &["--name", "CI"]);

    let table = stdout(dir.path(), &["member", "list"]);
    let json = stdout(dir.path(), &["member", "list", "--json"]);
    assert!(!table.contains(&issued.token) && !json.contains(&issued.token));
    assert!(table.contains(&issued.id) && table.contains("CI"));

    assert_eq!(
        stored_hashes(dir.path()).await,
        vec![(issued.id, sha256(&issued.token))]
    );
    let database = default_db(dir.path());
    for file in [database.clone(), database.with_extension("db-wal")] {
        let bytes = std::fs::read(&file).unwrap_or_default();
        let needle = issued.token.as_bytes();
        assert!(
            !bytes.windows(needle.len()).any(|window| window == needle),
            "the token is in {}",
            file.display()
        );
    }
}

#[tokio::test]
async fn a_new_token_replaces_the_old_one_and_only_the_new_one_matches() {
    let dir = tempfile::tempdir().unwrap();
    let issued = add(dir.path(), &[]);

    let rotated = stdout(dir.path(), &["member", "token", &issued.id, "--json"]);
    let rotated: serde_json::Value = serde_json::from_str(&rotated).unwrap();
    let new = rotated["token"].as_str().unwrap();

    assert_ne!(new, issued.token);
    let stored = stored_hashes(dir.path()).await;
    assert_eq!(stored, vec![(issued.id, sha256(new))]);
}

#[test]
fn removing_an_unknown_member_exits_1_and_names_it() {
    let dir = tempfile::tempdir().unwrap();
    add(dir.path(), &[]);
    choreography(dir.path())
        .args(["member", "remove", "m_zzzzzz"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("error: no member m_zzzzzz"));
    let members: serde_json::Value =
        serde_json::from_str(&stdout(dir.path(), &["member", "list", "--json"])).unwrap();
    assert_eq!(members.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_removed_member_is_gone_from_the_list_and_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let (kept, removed) = (add(dir.path(), &[]), add(dir.path(), &[]));

    stdout(dir.path(), &["member", "remove", &removed.id]);

    let hashes = stored_hashes(dir.path()).await;
    assert_eq!(hashes, vec![(kept.id.clone(), sha256(&kept.token))]);
    assert!(!stdout(dir.path(), &["member", "list"]).contains(&removed.id));
}

#[test]
fn a_token_or_authority_change_for_an_unknown_member_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        ["token", "m_zzzzzz", "--json"],
        ["authority", "m_zzzzzz", "on"],
    ] {
        choreography(dir.path())
            .arg("member")
            .args(args)
            .assert()
            .failure()
            .code(1)
            .stderr(contains("error: no member m_zzzzzz"));
    }
}

#[test]
fn authority_on_then_off_shows_in_the_json_list() {
    let dir = tempfile::tempdir().unwrap();
    let issued = add(dir.path(), &[]);
    let authority = |dir: &Path| {
        let list: serde_json::Value =
            serde_json::from_str(&stdout(dir, &["member", "list", "--json"])).unwrap();
        list[0]["authority"].as_bool().unwrap()
    };
    assert!(!authority(dir.path()));

    stdout(dir.path(), &["member", "authority", &issued.id, "on"]);
    assert!(authority(dir.path()));

    stdout(dir.path(), &["member", "authority", &issued.id, "off"]);
    assert!(!authority(dir.path()));
}

#[test]
fn add_with_authority_creates_an_authority() {
    let dir = tempfile::tempdir().unwrap();
    let json = stdout(dir.path(), &["member", "add", "--authority", "--json"]);
    let member: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(member["authority"], true);
    assert_eq!(member["name"], serde_json::Value::Null);
}

#[test]
fn a_name_over_64_characters_is_refused_and_no_member_is_added() {
    let dir = tempfile::tempdir().unwrap();
    let kept = "é".repeat(64);
    let refused = "é".repeat(65);
    add(dir.path(), &["--name", &kept]);

    choreography(dir.path())
        .args(["member", "add", "--name", &refused])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("the name is 65 characters; the most is 64"));

    let list = stdout(dir.path(), &["member", "list", "--json"]);
    let list: serde_json::Value = serde_json::from_str(&list).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
}

#[test]
fn the_db_flag_picks_the_file_the_members_live_in() {
    let dir = tempfile::tempdir().unwrap();
    let issued = add(dir.path(), &["--db", "other.db"]);

    assert!(dir.path().join("other.db").exists());
    assert!(!default_db(dir.path()).exists());
    let list = stdout(dir.path(), &["member", "list", "--db", "other.db"]);
    assert!(list.contains(&issued.id));
    assert!(!stdout(dir.path(), &["member", "list"]).contains(&issued.id));
}

#[test]
fn the_db_setting_in_the_config_file_is_what_member_commands_use() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("choreography.toml"), "db = \"board.db\"\n").unwrap();

    add(dir.path(), &[]);

    assert!(dir.path().join("board.db").exists());
}
