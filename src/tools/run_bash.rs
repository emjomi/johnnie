use std::{
    fs, io,
    path::PathBuf,
    process::{Command, Stdio},
};

use johnnie::home;
use rig::tool::PortableTool;

use super::TOOL_OUTPUT_LIMIT;

const SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RunBashArgs {
    /// The bash command to execute.
    command: String,
}

/// Runs bash in a sandbox whose writable `/tmp` is the session's workspace dir.
pub struct RunBash {
    workspace: PathBuf,
}

impl RunBash {
    pub fn new(workspace: PathBuf) -> Self {
        Self { workspace }
    }
}

impl PortableTool for RunBash {
    const NAME: &'static str = "run_bash";

    type Args = RunBashArgs;
    type Output = String;
    type Error = io::Error;

    fn description(&self) -> String {
        "Execute a bash command in a sandbox: read-only filesystem except /tmp \
         (the session's persistent directory, also $PWD); $HOME is the user's home; \
         env cleared; no network; no stdin."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(RunBashArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || {
            fs::create_dir_all(&workspace)?;
            let output = Command::new("bwrap")
                .args(["--ro-bind", "/", "/"])
                .args(["--bind", &workspace.to_string_lossy(), "/tmp"])
                .args(["--dev", "/dev"])
                .args(["--proc", "/proc"])
                .args([
                    "--unshare-net",
                    "--unshare-user",
                    "--unshare-ipc",
                    "--unshare-uts",
                    "--unshare-pid",
                    "--new-session",
                    "--die-with-parent",
                ])
                .arg("--clearenv")
                .args(["--setenv", "PATH", SANDBOX_PATH])
                .args(["--setenv", "HOME", &home()?.to_string_lossy()])
                .args(["--setenv", "TMPDIR", "/tmp"])
                .args(["--chdir", "/tmp"])
                .arg("--")
                .arg("bash")
                .arg("-c")
                .arg(&args.command)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()?;

            let stdout = String::from_utf8_lossy(&output.stdout)
                .trim_end()
                .to_string();
            let stderr = String::from_utf8_lossy(&output.stderr)
                .trim_end()
                .to_string();
            let content = [stdout, stderr]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            let is_empty = content.is_empty();

            let content = if content.chars().count() > TOOL_OUTPUT_LIMIT {
                let head: String = content.chars().take(TOOL_OUTPUT_LIMIT).collect();
                format!(
                    "Command output too long. Re-run with `head`/`tail` to see the rest. \
                    The first {TOOL_OUTPUT_LIMIT} characters:\n\n```\n{head}\n```"
                )
            } else {
                format!("```\n{content}\n```")
            };

            let failure = (!output.status.success()).then(|| output.status.to_string());
            Ok(match failure {
                None if is_empty => "Command executed successfully.".to_string(),
                None => content,
                Some(failure) if is_empty => format!("Command failed, {failure}."),
                Some(failure) => format!("Command failed, {failure}.\n\n{content}"),
            })
        })
        .await
        .map_err(io::Error::other)?
    }
}
