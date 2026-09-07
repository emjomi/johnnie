use std::{
    env, fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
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

/// The current uid, taken from HOME's owner because std exposes no getuid().
fn owner_uid() -> io::Result<u32> {
    let home = env::var("HOME").map_err(|_| io::Error::other("HOME is not set"))?;
    Ok(fs::metadata(&home)
        .map_err(|err| io::Error::other(format!("failed to read owner of {home}: {err}")))?
        .uid())
}

/// The daemon's private root: `/tmp/johnnie-<uid>`.
pub fn root_path() -> io::Result<PathBuf> {
    Ok(PathBuf::from(format!("/tmp/johnnie-{}", owner_uid()?)))
}

/// The daemon's socket inside [`root_path`].
pub fn socket_path() -> io::Result<PathBuf> {
    Ok(root_path()?.join("johnnie.sock"))
}

/// Ensures `path` is a private directory: 0700, owned by the current uid, no
/// group/world write bits (only they let another local user replace entries
/// below; root bypasses them). Created if missing, never re-permissioned.
/// One level deep: the caller secures the parent first.
pub fn ensure_dir(path: &Path) -> io::Result<()> {
    if let Err(err) = fs::DirBuilder::new().mode(0o700).create(path)
        && err.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(io::Error::other(format!(
            "create {}: {err}",
            path.display()
        )));
    }
    // stat the link itself: a symlink could otherwise impersonate a locked directory
    let meta = fs::symlink_metadata(path)
        .map_err(|err| io::Error::other(format!("stat {}: {err}", path.display())))?;
    let uid = owner_uid()?;
    if meta.uid() != uid || !meta.is_dir() || meta.permissions().mode() & 0o022 != 0 {
        return Err(io::Error::other(format!(
            "{} is not a private directory (uid {}, mode {:o})",
            path.display(),
            meta.uid(),
            meta.permissions().mode() & 0o777,
        )));
    }
    Ok(())
}
