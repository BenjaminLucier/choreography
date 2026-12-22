//! Which database the `serve` on an address is using, so `mcp` opens that file and no other, and
//! sends a token only to a board the user is running.
//!
//! `serve` writes the database's path under the user's data directory and holds a lock beside it
//! for as long as it runs. Whatever a stopped server left behind has no lock and counts for
//! nothing. The lock and the path are two files because Windows won't let a locked one be read.

use std::fs::{File, TryLockError};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::{config, db};

/// Where `serve` listening on `addr` is reached from this machine.
pub(crate) fn reachable(addr: SocketAddr) -> SocketAddr {
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, addr.port())
}

/// The lock and the path of the server on `addr`.
fn files(addr: SocketAddr) -> Option<(PathBuf, PathBuf)> {
    let directory = config::data_dir()?.join("serving");
    // `:` can't be in a file name on Windows.
    let name = reachable(addr).to_string().replace(':', "-");
    Some((
        directory.join(format!("{name}.lock")),
        directory.join(format!("{name}.db")),
    ))
}

/// Records that this process serves `database` on `addr`, for as long as the result is held.
pub(crate) async fn publish(addr: SocketAddr, database: &Path) -> Result<File> {
    let (lock, path) = files(addr).context("there is no home directory")?;
    if let Some(directory) = lock.parent() {
        db::create_private_dir(directory)?;
    }
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock)?;
    // An `mcp` looking at the lock holds it for an instant.
    let mut tries = 0;
    while let Err(error) = file.try_lock() {
        tries += 1;
        if tries == 20 {
            return Err(error).context("locking");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let database = std::path::absolute(database)?;
    let database = database.to_str().context("the path isn't UTF-8")?;
    std::fs::write(path, database)?;
    Ok(file)
}

/// The database of the server running on `addr`, or `None` when none says it is.
pub(crate) fn served(addr: SocketAddr) -> Result<Option<PathBuf>> {
    let Some((lock, path)) = files(addr) else {
        return Ok(None);
    };
    let file = match File::open(&lock) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("reading who is serving"),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(None),
        Err(TryLockError::WouldBlock) => Ok(Some(
            std::fs::read_to_string(path)
                .context("reading which database is served")?
                .into(),
        )),
        Err(TryLockError::Error(error)) => Err(error).context("reading who is serving"),
    }
}
