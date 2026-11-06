use std::{path::PathBuf, process::Stdio, time::Duration};

use johnnie::home;
use rig::tool::{PortableTool, ToolExecutionError};

use super::{SANDBOX_WORKSPACE, TOOL_OUTPUT_LIMIT};

const SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

const RUN_BASH_TIMEOUT: Duration = Duration::from_mins(10);

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RunBashArgs {
    /// The bash command to execute.
    command: String,
}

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
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        format!(
            "Execute a bash command in a sandbox: read-only filesystem except \
             {SANDBOX_WORKSPACE} (the session's persistent workspace, also $PWD); \
             $HOME is the user's home; env cleared; no network; no stdin."
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(RunBashArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        tokio::fs::create_dir_all(&self.workspace)
            .await
            .map_err(ToolExecutionError::from_error)?;
        let child = tokio::process::Command::new("bwrap")
            .args(["--ro-bind", "/", "/"])
            .args([
                "--bind",
                &self.workspace.to_string_lossy(),
                SANDBOX_WORKSPACE,
            ])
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
            .args([
                "--setenv",
                "HOME",
                &home()
                    .map_err(ToolExecutionError::from_error)?
                    .to_string_lossy(),
            ])
            .args(["--setenv", "TMPDIR", SANDBOX_WORKSPACE])
            .args(["--chdir", SANDBOX_WORKSPACE])
            .arg("--")
            .arg("bash")
            .arg("-c")
            .arg(&args.command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // bwrap is its pid namespace's init, so dropping the child — on a
            // timeout, or a dropped tool call — SIGKILLs the whole tree with it
            .kill_on_drop(true)
            .spawn()
            .map_err(ToolExecutionError::from_error)?;

        // a command's failed exit stays an `Ok` result below — the tool ran;
        // only a call that never got its answer fails
        let output = match tokio::time::timeout(RUN_BASH_TIMEOUT, child.wait_with_output()).await {
            Ok(output) => output.map_err(ToolExecutionError::from_error)?,
            Err(_) => {
                return Err(ToolExecutionError::timeout(format!(
                    "Command killed after a {}s timeout.",
                    RUN_BASH_TIMEOUT.as_secs()
                )));
            }
        };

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
    }
}
