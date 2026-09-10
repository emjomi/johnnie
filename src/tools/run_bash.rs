use std::{
    env, io,
    path::PathBuf,
    process::{Command, Stdio},
};

use johnnie::{ensure_dir, root_path};
use rig::tool::PortableTool;

use super::TOOL_OUTPUT_LIMIT;

const SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RunBashArgs {
    /// The bash command to execute.
    command: String,
}

/// Runs bash in a sandbox whose writable `/tmp` is the session's private dir.
pub struct RunBash {
    tmp_dir: PathBuf,
}

impl RunBash {
    pub fn new(tmp_dir: PathBuf) -> Self {
        Self { tmp_dir }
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
        let tmp_dir = self.tmp_dir.clone();
        tokio::task::spawn_blocking(move || {
            let home = env::var("HOME").map_err(|_| io::Error::other("HOME is not set"))?;
            // recreate the directories if a /tmp sweep removed them
            ensure_dir(&root_path()?)?;
            ensure_dir(&tmp_dir)?;
            let output = Command::new("bwrap")
                .args(["--ro-bind", "/", "/"])
                .args(["--bind", &tmp_dir.to_string_lossy(), "/tmp"])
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
                .args(["--setenv", "HOME", home.as_str()])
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
