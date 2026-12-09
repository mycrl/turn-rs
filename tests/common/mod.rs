#![allow(dead_code)]

use std::{
    io,
    path::{Path, PathBuf},
};

/// A temporary directory removed on drop, so a failing test leaves nothing behind.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> io::Result<Self> {
        let path = std::env::temp_dir().join(format!("turn-rs-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path)?;

        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Starts the server binary with a low open-file limit for the server process only.
#[cfg(unix)]
pub fn spawn_with_fd_limit(limit: u32, config: &Path) -> io::Result<tokio::process::Child> {
    // Paths go in as arguments so spaces in them survive the shell.
    tokio::process::Command::new("sh")
        .arg("-c")
        .arg(r#"ulimit -n "$0" && exec "$1" --config "$2""#)
        .arg(limit.to_string())
        .arg(env!("CARGO_BIN_EXE_turn-server"))
        .arg(config)
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
}
