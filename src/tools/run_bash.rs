use std::{
    env, io,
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
        "Execute a bash command in a sandbox: read-only filesystem except /tmp \
         (a fresh tmpfs per command, also $PWD); $HOME is the user's home; \
         env cleared; no network; no stdin."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(RunBashArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        tokio::task::spawn_blocking(move || {
            let home = env::var("HOME").map_err(|_| io::Error::other("HOME is not set"))?;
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
            let content = format!("```\n{content}\n```");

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
