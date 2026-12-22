#![allow(dead_code, reason = "each test binary uses some of these")]
//! What the black-box test binaries share.

use std::path::{Path, PathBuf};
use std::process::Command;

/// `choreography` in `dir`, with no `CHOREOGRAPHY_*` settings leaking in from the environment.
pub fn choreography(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_choreography"));
    for (key, _) in std::env::vars() {
        if key.starts_with("CHOREOGRAPHY_") || key == "RUST_LOG" {
            command.env_remove(key);
        }
    }
    home(&mut command, dir);
    command.current_dir(dir);
    command
}

/// Makes `dir` the home directory, so no test touches the real default database.
pub fn home(command: &mut Command, dir: &Path) {
    command
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("LOCALAPPDATA", dir)
        .env_remove("XDG_DATA_HOME");
}

/// Where the database is when nothing names one, for a home directory of `home`.
pub fn default_db(home: &Path) -> PathBuf {
    let data = if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else if cfg!(windows) {
        home.to_owned()
    } else {
        home.join(".local/share")
    };
    data.join("choreography").join("choreography.db")
}
