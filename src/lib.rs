use std::{
    env,
    ffi::OsString,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub enum Outgoing {
    Reasoning(String),
    Text(String),
    ToolCall {
        /// The call's id: its [`Outgoing::ToolResult`] carries the same one.
        id: String,
        name: String,
        args: String,
    },
    ToolResult {
        /// The id of the [`Outgoing::ToolCall`] this is the result of.
        id: String,
        output: String,
    },
    Compacting(String),
}

pub const TURN_END: &str = "null";

/// The user's home directory: `$HOME`, kept as bytes — every caller only
/// stats it or passes it to the sandbox, so non-UTF-8 does not matter.
pub fn home() -> io::Result<OsString> {
    env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))
}

/// The current uid, taken from HOME's owner because std exposes no getuid().
fn owner_uid() -> io::Result<u32> {
    let home = home()?;
    Ok(fs::metadata(&home)
        .map_err(|err| {
            io::Error::other(format!(
                "failed to read owner of {}: {err:#}",
                home.display()
            ))
        })?
        .uid())
}

/// The dir an XDG basedir value names: kept only if absolute — per the XDG
/// spec, an unset, empty or relative value all count as unset.
fn xdg_dir(value: Option<OsString>) -> Option<PathBuf> {
    value
        .filter(|value| Path::new(value).is_absolute())
        .map(PathBuf::from)
}

/// The user's XDG runtime dir: `$XDG_RUNTIME_DIR`, else `/run/user/<uid>` —
/// normally created 0700 by logind.
pub fn runtime_path() -> io::Result<PathBuf> {
    Ok(match xdg_dir(env::var_os("XDG_RUNTIME_DIR")) {
        Some(dir) => dir,
        None => PathBuf::from(format!("/run/user/{}", owner_uid()?)),
    })
}

/// The daemon's socket inside [`runtime_path`].
pub fn socket_path() -> io::Result<PathBuf> {
    Ok(runtime_path()?.join("johnnie.sock"))
}

/// The dir of a session id: `johnnie/sessions/<id>` under `$XDG_STATE_HOME`
/// (else `$HOME/.local/state`) — it outlives a `/tmp` sweep. Daemon-owned;
/// the agent writes only inside its [`workspace_path`] subdir.
pub fn session_path(id: &str) -> io::Result<PathBuf> {
    let state = match xdg_dir(env::var_os("XDG_STATE_HOME")) {
        Some(state) => state,
        None => PathBuf::from(home()?).join(".local/state"),
    };
    Ok(state.join("johnnie").join("sessions").join(id))
}

/// The workspace dir of a session id: the `workspace/` subdir of
/// [`session_path`] — the one dir the session's `run_bash` sandbox writes.
pub fn workspace_path(id: &str) -> io::Result<PathBuf> {
    Ok(session_path(id)?.join("workspace"))
}

/// The daemon's config: `johnnie/config.json` under `$XDG_CONFIG_HOME`
/// (else `$HOME/.config`) — config is what the config home is for.
pub fn config_path() -> io::Result<PathBuf> {
    let config = match xdg_dir(env::var_os("XDG_CONFIG_HOME")) {
        Some(config) => config,
        None => PathBuf::from(home()?).join(".config"),
    };
    Ok(config.join("johnnie").join("config.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_dir_keeps_only_an_absolute_value() {
        // per the XDG spec, unset, empty and relative values all count as unset
        assert_eq!(
            xdg_dir(Some("/state".into())),
            Some(PathBuf::from("/state"))
        );
        assert_eq!(xdg_dir(None), None);
        assert_eq!(xdg_dir(Some("".into())), None);
        assert_eq!(xdg_dir(Some("state".into())), None);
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
                id: "c1".into(),
                name: "run_bash".into(),
                args: r#"{"command": "ls"}"#.into(),
            },
            Outgoing::ToolResult {
                id: "c1".into(),
                output: "line\n".into(),
            },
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
