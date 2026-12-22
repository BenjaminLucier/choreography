//! The `choreography` binary, the way a person runs it, in a temporary working directory.

use assert_cmd::assert::OutputAssertExt;
use predicates::str::contains;

mod common;

use common::{choreography, default_db};

#[test]
fn config_init_then_show_prints_the_defaults() {
    let dir = tempfile::tempdir().unwrap();
    choreography(dir.path())
        .args(["config", "init"])
        .assert()
        .success();
    assert!(dir.path().join("choreography.toml").exists());

    let shown = choreography(dir.path())
        .args(["config", "show"])
        .output()
        .unwrap();
    assert!(shown.status.success());
    let shown = String::from_utf8(shown.stdout).unwrap();
    for line in [
        "addr = \"127.0.0.1:4790\"",
        "retention = \"7d\"",
        "log_format = \"pretty\"",
        "short_chars = 280",
        "per_member_burst = 50",
    ] {
        assert!(shown.contains(line), "missing `{line}` in:\n{shown}");
    }
    let database = default_db(dir.path()).display().to_string();
    assert!(shown.contains(&database), "{shown}");
}

#[test]
fn config_init_refuses_to_overwrite_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("choreography.toml");
    std::fs::write(&path, "retention = \"1h\"\n").unwrap();
    choreography(dir.path())
        .args(["config", "init"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("error: choreography.toml already exists"));
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "retention = \"1h\"\n"
    );
}

#[test]
fn config_show_reads_the_file_given_with_config() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("board.toml"), "retention = \"forever\"\n").unwrap();
    choreography(dir.path())
        .args(["--config", "board.toml", "config", "show"])
        .assert()
        .success()
        .stdout(contains("retention = \"forever\""));
}

#[test]
fn an_unknown_key_in_the_file_stops_the_command_naming_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("choreography.toml"), "retenshun = \"1h\"\n").unwrap();
    choreography(dir.path())
        .args(["config", "show"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("retenshun"));
}

/// Kills the server when the test ends, however it ends.
struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The status line of `GET path`, or `None` while nothing answers.
fn get(port: u16, path: &str) -> Option<String> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    Some(reply)
}

#[test]
fn serve_answers_its_health_route() {
    // A free port: bind to 0, note it, let go. Nothing else is likely to take it in between.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let dir = tempfile::tempdir().unwrap();
    let mut command = choreography(dir.path());
    command
        .args(["serve", "--addr", &format!("127.0.0.1:{port}")])
        .stdout(std::process::Stdio::null());
    let _server = Server(command.spawn().unwrap());

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let reply = loop {
        if let Some(reply) = get(port, "/health") {
            break reply;
        }
        assert!(std::time::Instant::now() < deadline, "serve never answered");
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(reply.ends_with("ok"), "{reply}");
}
