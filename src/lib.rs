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
    ToolResult(String),
    Compacting(String),
}

pub const TURN_END: &str = "null";

/// The current uid, taken from HOME's owner because std exposes no getuid().
fn owner_uid() -> io::Result<u32> {
    let home = env::var("HOME").map_err(|_| io::Error::other("HOME is not set"))?;
    Ok(fs::metadata(&home)
        .map_err(|err| io::Error::other(format!("failed to read owner of {home}: {err:#}")))?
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

/// The private workspace dir of a session id inside [`root_path`].
pub fn workspace_path(id: &str) -> io::Result<PathBuf> {
    Ok(root_path()?.join(id))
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
            "create {}: {err:#}",
            path.display()
        )));
    }
    // stat the link itself: a symlink could otherwise impersonate a locked directory
    let meta = fs::symlink_metadata(path)
        .map_err(|err| io::Error::other(format!("stat {}: {err:#}", path.display())))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch dir under the system temp; each test owns a distinct name.
    fn scratch(name: &str) -> PathBuf {
        let path = env::temp_dir().join(format!("johnnie-test-{name}"));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn ensure_dir_creates_a_private_dir() {
        let dir = scratch("create");
        ensure_dir(&dir).unwrap();
        let meta = fs::symlink_metadata(&dir).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ensure_dir_accepts_an_existing_private_dir() {
        let dir = scratch("existing");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_dir(&dir).unwrap();
        ensure_dir(&dir).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ensure_dir_rejects_shared_write_bits() {
        for mode in [0o770, 0o702] {
            let dir = scratch("writable");
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            assert!(ensure_dir(&dir).is_err(), "mode {mode:o} must be rejected");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn ensure_dir_rejects_a_symlink_and_a_file() {
        let real = scratch("symlink-real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        let link = env::temp_dir().join("johnnie-test-symlink");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(ensure_dir(&link).is_err(), "a symlink must be rejected");

        let file = scratch("file");
        fs::write(&file, b"x").unwrap();
        assert!(
            ensure_dir(&file).is_err(),
            "a regular file must be rejected"
        );

        fs::remove_file(&link).unwrap();
        fs::remove_dir_all(&real).unwrap();
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn workspace_path_joins_the_root() {
        assert_eq!(
            workspace_path("a-id").unwrap(),
            root_path().unwrap().join("a-id")
        );
    }

    #[test]
    fn turn_end_never_parses_as_an_event() {
        assert!(serde_json::from_str::<Outgoing>(TURN_END).is_err());
    }

    #[test]
    fn outgoing_events_round_trip_as_single_lines() {
        let events = [
            Outgoing::Reasoning("think".into()),
            Outgoing::Text("hello\nworld".into()),
            Outgoing::ToolCall {
                name: "run_bash".into(),
                args: r#"{"command": "ls"}"#.into(),
            },
            Outgoing::ToolResult("line\n".into()),
            Outgoing::Compacting("did\nthings".into()),
        ];
        for event in events {
            let line = serde_json::to_string(&event).unwrap();
            assert!(!line.contains('\n'), "event must occupy one line: {line}");
            let back: Outgoing = serde_json::from_str(&line).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), line);
        }
    }
}
