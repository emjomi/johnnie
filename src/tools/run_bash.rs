use std::{
    io,
    process::{Command, Stdio},
};

use rig::tool::PortableTool;

const SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RunBashArgs {
    /// The bash command to execute.
    command: String,
}

pub struct RunBash;

impl PortableTool for RunBash {
    const NAME: &'static str = "run_bash";

    type Args = RunBashArgs;
    type Output = String;
    type Error = io::Error;

    fn description(&self) -> String {
        "Execute a bash command in a bubblewrap sandbox.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(RunBashArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        tokio::task::spawn_blocking(move || {
            let output = Command::new("bwrap")
                .args(["--ro-bind", "/", "/"])
                .args(["--tmpfs", "/tmp"])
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
                .args(["--setenv", "HOME", "/tmp"])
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
            let content = format!("```\n{content}\n```");

            Ok(match output.status.code() {
                Some(0) => {
                    if is_empty {
                        "Command executed successfully.".to_string()
                    } else {
                        content
                    }
                }
                Some(code) => {
                    if is_empty {
                        format!("Command failed with exit code {code}.")
                    } else {
                        format!("Command failed with exit code {code}.\n\n{content}")
                    }
                }
                None => {
                    if is_empty {
                        "Command terminated unexpectedly. No output was captured.".to_string()
                    } else {
                        format!("Command terminated unexpectedly. Output captured:\n\n{content}")
                    }
                }
            })
        })
        .await
        .map_err(io::Error::other)?
    }
}
