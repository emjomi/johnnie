use std::{
    env, fs, io,
    os::unix::fs::MetadataExt,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub enum Outgoing {
    Reasoning(String),
    Text(String),
    ToolCall { name: String, args: String },
    ToolResult { output: String },
}

pub const TURN_END: &str = "null";

/// Where the socket lives. Keyed by uid, taken from HOME's owner because std
/// has no getuid().
pub fn socket_path() -> io::Result<PathBuf> {
    let home = env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| io::Error::other("HOME is not set"))?;
    let uid = fs::metadata(&home)
        .map_err(|err| {
            io::Error::other(format!("failed to read owner of {}: {err}", home.display()))
        })?
        .uid();
    Ok(PathBuf::from(format!("/tmp/johnnie-{uid}/johnnie.sock")))
}
