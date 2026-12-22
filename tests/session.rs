//! `choreography mcp`, through the binary and an rmcp client on its pipes, against a real `serve`.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tempfile::TempDir;

mod common;

use common::{choreography, default_db, home};

type Client = RunningService<RoleClient, ()>;

/// A free port, let go at once.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A running `serve` on the default database of its own home directory. Killed when dropped.
struct Board {
    home: TempDir,
    child: Child,
    port: u16,
}

impl Board {
    fn start() -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut child = choreography(home.path())
            .args(["serve", "--addr", "127.0.0.1:0"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let deadline = Instant::now() + Duration::from_secs(10);
        let port = loop {
            let line = lines.next().expect("the server stopped").unwrap();
            if let Some((_, rest)) = line.split_once("addr=127.0.0.1:") {
                break rest.split_whitespace().next().unwrap().parse().unwrap();
            }
            assert!(Instant::now() < deadline, "no listening line");
        };
        std::thread::spawn(move || for _ in lines {});
        Self { home, child, port }
    }

    fn members(&self) -> Vec<Value> {
        let output = choreography(self.home.path())
            .args(["member", "list", "--json"])
            .output()
            .unwrap();
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// A session started in some other directory, with the same home.
    async fn session(&self) -> Session {
        Session::start(self.home.path(), self.port, &[]).await
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A `choreography mcp` process and the client on its pipes.
struct Session {
    child: tokio::process::Child,
    client: Client,
    _cwd: TempDir,
}

impl Session {
    async fn start(home_dir: &Path, port: u16, args: &[&str]) -> Self {
        let cwd = tempfile::tempdir().unwrap();
        let mut command = choreography(cwd.path());
        home(&mut command, home_dir);
        command
            .args(["mcp", "--addr", &format!("127.0.0.1:{port}")])
            .args(args);
        let mut child = tokio::process::Command::from(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pipes = (child.stdout.take().unwrap(), child.stdin.take().unwrap());
        let client = ().serve(pipes).await.unwrap();
        Self {
            child,
            client,
            _cwd: cwd,
        }
    }

    async fn call(&self, tool: &'static str, arguments: Value) -> CallToolResult {
        let arguments = arguments.as_object().unwrap().clone();
        self.client
            .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
            .await
            .unwrap()
    }

    async fn ok(&self, tool: &'static str, arguments: Value) -> Value {
        let result = self.call(tool, arguments).await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        result.structured_content.unwrap()
    }

    async fn refused(&self, tool: &'static str, arguments: Value) -> (String, String) {
        let result = self.call(tool, arguments).await;
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let body = result.structured_content.unwrap();
        let text = |key: &str| body[key].as_str().unwrap().to_owned();
        (text("code"), text("message"))
    }

    /// Closes the session's stdin and waits for the process to end by itself.
    async fn end(mut self) {
        self.client.cancel().await.unwrap();
        exited_cleanly(&mut self.child).await;
    }
}

async fn exited_cleanly(child: &mut tokio::process::Child) {
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("mcp didn't exit")
        .unwrap();
    assert!(status.success(), "{status}");
}

#[tokio::test]
async fn every_tool_is_listed_before_join_and_the_board_ones_say_to_join() {
    let board = Board::start();
    let session = board.session().await;

    let listed = session.client.list_all_tools().await.unwrap();
    let mut names: Vec<&str> = listed.iter().map(|tool| tool.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "acknowledge",
            "board",
            "join",
            "leave",
            "profile",
            "read",
            "search",
            "send",
            "status"
        ]
    );
    let instructions = session.client.peer_info().unwrap().instructions.clone();
    assert!(instructions.unwrap().contains("Call `join` first"));
    for tool in ["board", "leave"] {
        let (code, message) = session.refused(tool, json!({})).await;
        assert_eq!(code, "not_joined");
        assert!(message.contains("`join`"), "{message}");
    }
    assert_eq!(board.members(), Vec::<Value>::new());
}

#[tokio::test]
async fn joined_sessions_talk_and_leaving_keeps_the_messages_and_the_name() {
    let board = Board::start();
    let writer = board.session().await;
    let reader = board.session().await;

    let joined = writer.ok("join", json!({"name": "writer"})).await;
    assert!(!joined.to_string().contains("chg_"), "{joined}");
    let writer_id = joined["id"].as_str().unwrap().to_owned();
    let joined = reader.ok("join", json!({"name": "reader"})).await;
    let reader_id = joined["id"].as_str().unwrap().to_owned();
    assert_ne!(writer_id, reader_id);
    assert!(board.members().iter().all(|m| m["authority"] == false));
    let (code, _) = writer.refused("join", json!({"name": "again"})).await;
    assert_eq!(code, "invalid");

    let sent = writer
        .ok("send", json!({"short": "hello", "to": [reader_id]}))
        .await;
    assert!(sent["inbox"].is_object(), "{sent}");
    let missed = reader.ok("read", json!({})).await;
    assert_eq!(missed["forYou"][0]["id"], sent["id"]);
    let (code, _) = writer.refused("send", json!({"short": ""})).await;
    assert_eq!(code, "invalid", "the board's own refusals pass through");

    assert_eq!(
        writer.ok("leave", json!({})).await["left"],
        writer_id.as_str()
    );
    assert_eq!(board.members().len(), 1);
    let found = reader.ok("search", json!({"query": "hello"})).await;
    assert_eq!(found["messages"][0]["from"]["name"], "writer");
    let (code, _) = writer.refused("board", json!({})).await;
    assert_eq!(code, "not_joined");
    let again = writer.ok("join", json!({"name": "writer"})).await;
    assert_ne!(again["id"], writer_id.as_str());

    writer.end().await;
    reader.end().await;
}

#[tokio::test]
async fn the_end_of_stdin_signs_out() {
    let board = Board::start();
    let session = board.session().await;
    session.ok("join", json!({"name": "brief"})).await;
    assert_eq!(board.members().len(), 1);

    session.end().await;

    assert_eq!(board.members(), Vec::<Value>::new());
}

#[cfg(unix)]
#[tokio::test]
async fn an_interrupt_or_termination_signs_out() {
    let board = Board::start();
    for signal in ["-INT", "-TERM"] {
        let mut session = board.session().await;
        session.ok("join", json!({"name": "signalled"})).await;
        let pid = session.child.id().unwrap().to_string();
        let sent = std::process::Command::new("kill")
            .args([signal, &pid])
            .status()
            .unwrap();
        assert!(sent.success());

        exited_cleanly(&mut session.child).await;

        assert_eq!(board.members(), Vec::<Value>::new(), "{signal}");
    }
}

#[tokio::test]
async fn without_a_running_board_join_says_to_start_one_and_adds_nobody() {
    let home = tempfile::tempdir().unwrap();
    let session = Session::start(home.path(), free_port(), &[]).await;

    let (code, message) = session.refused("join", json!({"name": "early"})).await;

    assert_eq!(code, "unavailable");
    assert!(message.contains("choreography serve"), "{message}");
    assert!(!default_db(home.path()).exists());
    session.end().await;
}

#[tokio::test]
async fn a_board_on_another_database_is_said_so_and_gets_nobody() {
    let board = Board::start();
    let other = board.home.path().join("other.db");
    let other = other.to_str().unwrap();
    let added = choreography(board.home.path())
        .args(["member", "add", "--db", other])
        .output()
        .unwrap();
    assert!(added.status.success());
    let session = Session::start(board.home.path(), board.port, &["--db", other]).await;

    let (code, message) = session.refused("join", json!({"name": "lost"})).await;

    assert_eq!(code, "unavailable");
    assert!(message.contains("does not use the database"), "{message}");
    let listed = choreography(board.home.path())
        .args(["member", "list", "--json", "--db", other])
        .output()
        .unwrap();
    let listed: Vec<Value> = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed.len(), 1, "only the one added by hand: {listed:?}");
}

#[tokio::test]
async fn a_board_that_stops_is_reported() {
    let mut board = Board::start();
    let session = board.session().await;
    session.ok("join", json!({"name": "stranded"})).await;
    board.child.kill().unwrap();
    board.child.wait().unwrap();

    let (code, message) = session.refused("board", json!({})).await;

    assert_eq!(code, "unavailable");
    assert!(message.contains("choreography serve"), "{message}");
    session.end().await;
}
