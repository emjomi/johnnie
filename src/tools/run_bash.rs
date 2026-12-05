mod policy;
mod proxy;

pub(crate) use policy::EgressPolicy;

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use anyhow::{Context, ensure};
use johnnie::home;
use rig::tool::{PortableTool, ToolExecutionError};

use super::{SANDBOX_WORKSPACE, TOOL_OUTPUT_LIMIT};
use proxy::Egress;

const SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

const RUN_BASH_TIMEOUT: Duration = Duration::from_mins(10);

// Hide host sockets under /run, but keep removable media visible.
const MEDIA_DIR: &str = "/run/media";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RunBashArgs {
    /// The bash command to execute.
    command: String,
}

pub struct RunBash {
    workspace: PathBuf,
    allowed_hosts: EgressPolicy,
}

impl RunBash {
    pub fn new(workspace: PathBuf, allowed_hosts: EgressPolicy) -> Self {
        Self {
            workspace,
            allowed_hosts,
        }
    }

    async fn prepare_egress(&self, runtime: Option<&Path>) -> anyhow::Result<Option<Egress>> {
        if self.allowed_hosts.is_empty() {
            return Ok(None);
        }
        let runtime = runtime.context("the runtime directory does not exist")?;
        let egress = Egress::bind_at(runtime, self.allowed_hosts.clone())
            .await
            .with_context(|| {
                format!(
                    "its egress socket could not be bound under {}",
                    runtime.display()
                )
            })?;
        Ok(Some(egress))
    }

    async fn run(&self, runtime: &Path, args: RunBashArgs) -> Result<String, ToolExecutionError> {
        tokio::fs::create_dir_all(&self.workspace)
            .await
            .map_err(ToolExecutionError::from_error)?;
        let workspace = tokio::fs::canonicalize(&self.workspace)
            .await
            .map_err(ToolExecutionError::from_error)?;
        let runtime = resolve_runtime(runtime, &workspace)
            .await
            .map_err(|err| ToolExecutionError::other(format!("{err:#}")))?;
        let runtime = runtime.as_deref();
        let egress = self.prepare_egress(runtime).await.map_err(|err| {
            ToolExecutionError::other(format!("Cannot set up run_bash proxy: {err:#}"))
        })?;
        let child = spawn_sandbox(&args.command, &workspace, runtime, egress.as_ref())
            .map_err(ToolExecutionError::from_error)?;
        let mut output = wait_for_command(child, egress.as_ref(), RUN_BASH_TIMEOUT).await?;
        if egress.is_some() {
            strip_relay_marker(&mut output)?;
        }
        Ok(format_command_output(&output))
    }
}

impl PortableTool for RunBash {
    const NAME: &'static str = "run_bash";

    type Args = RunBashArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        let network = if self.allowed_hosts.is_empty() {
            "no network".to_string()
        } else {
            format!(
                "network only through a per-run proxy restricted to {}",
                self.allowed_hosts
            )
        };
        format!(
            "Execute a bash command in a sandbox: read-only filesystem except \
             {SANDBOX_WORKSPACE} (the session's persistent workspace, also $PWD); \
             $HOME is the user's home; env cleared; {network}; no stdin."
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(RunBashArgs))
            .expect("args schema always serializes to JSON")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let runtime = johnnie::runtime_path().map_err(ToolExecutionError::from_error)?;
        self.run(&runtime, args).await
    }
}

async fn resolve_runtime(runtime: &Path, workspace: &Path) -> anyhow::Result<Option<PathBuf>> {
    match tokio::fs::canonicalize(runtime).await {
        Ok(path) => {
            let is_dir = tokio::fs::metadata(&path)
                .await
                .with_context(|| format!("cannot inspect runtime directory {}", path.display()))?
                .is_dir();
            ensure!(is_dir, "runtime path must be a directory");
            ensure!(
                !workspace.starts_with(&path) && !path.starts_with(workspace),
                "workspace and runtime directory must not overlap"
            );
            Ok(Some(path))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error)
            .with_context(|| format!("cannot resolve runtime directory {}", runtime.display())),
    }
}

fn format_command_output(output: &Output) -> String {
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
    match failure {
        None if is_empty => "Command executed successfully.".to_string(),
        None => content,
        Some(failure) if is_empty => format!("Command failed, {failure}."),
        Some(failure) => format!("Command failed, {failure}.\n\n{content}"),
    }
}

fn spawn_sandbox(
    command: &str,
    workspace: &Path,
    runtime: Option<&Path>,
    egress: Option<&Egress>,
) -> io::Result<tokio::process::Child> {
    let mut sandbox = tokio::process::Command::new("bwrap");
    sandbox
        .args(["--ro-bind", "/", "/"])
        .arg("--bind")
        .arg(workspace)
        .arg(SANDBOX_WORKSPACE)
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
        .args(["--tmpfs", "/run"])
        .arg("--clearenv")
        .args(["--setenv", "PATH", SANDBOX_PATH])
        .args(["--setenv", "HOME", &home()?.to_string_lossy()])
        .args(["--setenv", "TMPDIR", SANDBOX_WORKSPACE])
        .args(["--chdir", SANDBOX_WORKSPACE]);
    let media_dir = Path::new(MEDIA_DIR);
    if media_dir.is_dir() && !runtime.is_some_and(|path| media_dir.starts_with(path)) {
        sandbox.args(["--ro-bind", MEDIA_DIR, MEDIA_DIR]);
    }
    if let Some(runtime) = runtime.filter(|path| runtime_needs_mask(path)) {
        sandbox
            .arg("--tmpfs")
            .arg(runtime)
            .arg("--remount-ro")
            .arg(runtime);
    }
    if let Some(egress) = egress {
        sandbox
            .args(["--dir", EGRESS_DIR, "--ro-bind"])
            .arg(egress.address())
            .arg(EGRESS_SOCKET);
    }
    sandbox.args(["--remount-ro", "/run", "--", "bash", "-c", "--"]);
    if egress.is_some() {
        sandbox
            .args([RELAY_SCRIPT, "run_bash"])
            .arg(RELAY_ADDR.ip().to_string())
            .arg(RELAY_ADDR.port().to_string())
            .args([EGRESS_SOCKET, PROXY_PROBE_HOST, RELAY_READY])
            .arg(RUN_BASH_TIMEOUT.as_secs().to_string());
    }
    sandbox.arg(command);
    sandbox
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // killing bwrap tears down the PID namespace and its process tree
        .kill_on_drop(true)
        .spawn()
}

const RELAY_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128);
const EGRESS_DIR: &str = "/run/egress";
const EGRESS_SOCKET: &str = "/run/egress/egress.sock";
const RELAY_SCRIPT: &str = include_str!("run_bash/relay.sh");
const PROXY_PROBE_HOST: &str = "johnnie-proxy";
const RELAY_READY: &str = "proxy ready\n";

fn strip_relay_marker(output: &mut Output) -> Result<(), ToolExecutionError> {
    if !output.stdout.starts_with(RELAY_READY.as_bytes()) {
        return Err(ToolExecutionError::other(format!(
            "run_bash proxy did not become ready. {}",
            format_command_output(output)
        )));
    }
    output.stdout.drain(..RELAY_READY.len());
    Ok(())
}

fn runtime_needs_mask(runtime: &Path) -> bool {
    // /tmp is replaced by the workspace; /run is empty except for media
    !runtime.starts_with(SANDBOX_WORKSPACE)
        && (!runtime.starts_with("/run") || runtime.starts_with(MEDIA_DIR))
}

async fn wait_for_command(
    child: tokio::process::Child,
    egress: Option<&Egress>,
    timeout: Duration,
) -> Result<Output, ToolExecutionError> {
    match tokio::time::timeout(timeout, async {
        let output = child.wait_with_output();
        match egress {
            None => output.await,
            // dropping the proxy future also closes its active connections
            Some(egress) => tokio::select! {
                output = output => output,
                never = egress.serve_connections() => never,
            },
        }
    })
    .await
    {
        Ok(output) => output.map_err(ToolExecutionError::from_error),
        Err(_) => Err(ToolExecutionError::timeout(format!(
            "Command killed after a {}s timeout.",
            timeout.as_secs()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::TestDir;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        task::JoinHandle,
        time::timeout,
    };

    #[test]
    fn runtime_mask_accounts_for_the_sandbox_mounts() {
        for (runtime, mask) in [
            ("/home/user/runtime", true),
            ("/var/tmp/runtime", true),
            ("/run/media/disk/runtime", true),
            ("/run/user/1000", false),
            ("/tmp/runtime", false),
        ] {
            assert_eq!(runtime_needs_mask(Path::new(runtime)), mask, "{runtime}");
        }
    }

    fn policy(rules: &[&str]) -> EgressPolicy {
        rules
            .iter()
            .map(|rule| rule.parse().expect("the rule parses"))
            .collect()
    }

    fn run_bash(dir: &Path, rules: &[&str]) -> RunBash {
        RunBash::new(dir.join("workspace"), policy(rules))
    }

    fn runtime(dir: &Path) -> PathBuf {
        let runtime = dir.join("r");
        std::fs::create_dir(&runtime).unwrap();
        runtime.canonicalize().unwrap()
    }

    async fn origin(body: &str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the origin listens");
        let port = listener.local_addr().unwrap().port();
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        tokio::spawn(async move {
            let (mut origin, _) = listener.accept().await.expect("the egress connects");
            timeout(Duration::from_secs(5), async {
                let mut reader = BufReader::new(&mut origin);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    let read = reader.read_until(b'\n', &mut line).await.unwrap();
                    assert_ne!(read, 0, "the request ends before its headers are complete");
                    if line == b"\r\n" {
                        break;
                    }
                }
            })
            .await
            .expect("the request headers arrive in time");
            origin.write_all(answer.as_bytes()).await.unwrap();
            origin.shutdown().await.unwrap();
        });
        port
    }

    // an origin that never hangs up, answering every request on whatever
    // connection carries it and counting the connections it took
    async fn persistent_origin(
        concurrent_requests: usize,
    ) -> (u16, Arc<AtomicUsize>, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the origin listens");
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = connections.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(concurrent_requests));
        let server = tokio::spawn(async move {
            loop {
                let (mut origin, _) = listener.accept().await.expect("the test origin accepts");
                accepted.fetch_add(1, Ordering::SeqCst);
                let answers = requests.clone();
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    // every request this connection carries, in order
                    let mut chunk = [0u8; 1024];
                    loop {
                        let mut head = Vec::new();
                        loop {
                            match origin.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(read) => head.extend_from_slice(&chunk[..read]),
                            }
                            if head.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        barrier.wait().await;
                        let number = answers.fetch_add(1, Ordering::SeqCst) + 1;
                        let body = format!("served-{number}");
                        let answer = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                            body.len()
                        );
                        if origin.write_all(answer.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (port, connections, server)
    }

    async fn stop_origin(server: JoinHandle<()>) {
        server.abort();
        if let Err(err) = server.await {
            assert!(err.is_cancelled(), "test origin failed: {err}");
        }
    }

    #[test]
    fn the_description_shows_the_hosts_egress_is_limited_to() {
        let description = run_bash(
            std::path::Path::new("/unused"),
            &["pypi.org", "*.crates.io:8080"],
        )
        .description();
        assert!(description.contains("pypi.org"), "{description}");
        assert!(description.contains("*.crates.io:8080"), "{description}");
        assert!(description.contains("proxy"), "{description}");
    }

    #[test]
    fn a_sandbox_without_hosts_says_so() {
        let description = run_bash(std::path::Path::new("/unused"), &[]).description();
        assert!(description.contains("no network"), "{description}");
    }

    #[tokio::test]
    async fn wired_run_sets_proxy_env_and_preserves_command_exit_status() {
        let dir = TestDir::new("wired-env");
        let tool = run_bash(dir.path(), &["example.org"]);
        let output = tool
            .run(&runtime(dir.path()), RunBashArgs {
                command:
                    r#"printf '%s\n' "$http_proxy" "$https_proxy" "$HTTP_PROXY" "$HTTPS_PROXY" "${no_proxy-<unset>}" "${NO_PROXY-<unset>}"; exit 17"#
                        .to_string(),
            })
            .await
            .expect("a wired run runs its command");
        let proxy = format!("http://{RELAY_ADDR}");
        assert_eq!(
            output,
            format!(
                "Command failed, exit status: 17.\n\n```\n{proxy}\n{proxy}\n{proxy}\n{proxy}\n<unset>\n<unset>\n```"
            )
        );
    }

    #[tokio::test]
    async fn a_wired_run_reaches_the_host_its_policy_opens() {
        let port = origin("served").await;
        let dir = TestDir::new("wired-allowed");
        let tool = run_bash(dir.path(), &[&format!("127.0.0.1:{port}")]);
        let output = tool
            .run(
                &runtime(dir.path()),
                RunBashArgs {
                    command: format!("curl -sS --fail http://127.0.0.1:{port}/p"),
                },
            )
            .await
            .expect("a wired run runs its command");
        assert!(output.contains("served"), "{output}");
    }

    #[tokio::test]
    async fn a_wired_run_reads_to_its_end_when_the_origin_hangs_up() {
        // a command that reads until the close must end, not wait the run out
        let port = origin("served").await;
        let dir = TestDir::new("half-close");
        let tool = run_bash(dir.path(), &[&format!("127.0.0.1:{port}")]);
        let output = tool
            .run(&runtime(dir.path()), RunBashArgs {
                command: format!(
                    "exec 3<>/dev/tcp/127.0.0.1/3128; \
                     printf 'GET http://127.0.0.1:{port}/p HTTP/1.1\\r\\nHost: 127.0.0.1:{port}\\r\\nConnection: close\\r\\n\\r\\n' >&3; \
                     timeout 5 cat <&3"
                ),
            })
            .await
            .expect("the answer and its EOF reach the sandbox");
        assert!(!output.starts_with("Command failed"), "{output}");
        assert!(output.contains("200 OK"), "{output}");
        assert!(output.contains("served"), "{output}");
    }

    #[tokio::test]
    async fn a_tunnel_delivers_a_delayed_reply_after_client_eof() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).await.unwrap();
            assert_eq!(request, b"ping");
            tokio::time::sleep(Duration::from_secs(1)).await;
            stream.write_all(b"pong").await.unwrap();
        });
        let dir = TestDir::new("delayed-reply");
        let tool = run_bash(dir.path(), &[&format!("127.0.0.1:{port}")]);
        let output = tool.run(&runtime(dir.path()), RunBashArgs {
            command: format!("printf ping | timeout 10 socat -t 5 - PROXY:{}:127.0.0.1:{port},proxyport={}", RELAY_ADDR.ip(), RELAY_ADDR.port()),
        }).await.unwrap();
        assert_eq!(output, "```\npong\n```");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_wired_run_can_make_multiple_requests() {
        let (port, connections, server) = persistent_origin(1).await;
        let dir = TestDir::new("keepalive");
        let tool = run_bash(dir.path(), &[&format!("127.0.0.1:{port}")]);
        let output = tool
            .run(
                &runtime(dir.path()),
                RunBashArgs {
                    command: format!(
                        "curl -sS --fail http://127.0.0.1:{port}/a http://127.0.0.1:{port}/b"
                    ),
                },
            )
            .await;
        stop_origin(server).await;
        let output = output.expect("both requests succeed");
        assert!(!output.starts_with("Command failed"), "{output}");
        assert!(output.contains("served-1"), "{output}");
        assert!(output.contains("served-2"), "{output}");

        assert_eq!(connections.load(Ordering::SeqCst), 2, "{output}");
    }

    #[tokio::test]
    async fn one_relay_serves_many_requests_at_once() {
        let (port, _, server) = persistent_origin(4).await;
        let dir = TestDir::new("wired-fork");
        let tool = run_bash(dir.path(), &[&format!("127.0.0.1:{port}")]);
        let output = tool
            .run(&runtime(dir.path()), RunBashArgs {
                command: format!(
                    "for i in 1 2 3 4; do curl --max-time 5 -sS --fail \"http://127.0.0.1:{port}/$i\" & done; wait"
                ),
            })
            .await;
        stop_origin(server).await;
        let output = output.expect("the one relay serves every request at once");
        let served = output.matches("served-").count();
        assert_eq!(served, 4, "the relay served {served} of 4: {output}");
    }

    #[tokio::test]
    async fn a_proxy_bind_failure_prevents_the_command_from_running() {
        let dir = TestDir::new("unwired");
        let tool = run_bash(dir.path(), &["example.org"]);
        let runtime = runtime(dir.path());
        std::fs::write(runtime.join("johnnie"), "blocks socket creation").unwrap();
        let error = tool
            .run(
                &runtime,
                RunBashArgs {
                    command: "touch marker".into(),
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(!tool.workspace.join("marker").exists());
        assert!(error.contains("could not be bound"), "{error}");
    }

    #[tokio::test]
    async fn a_missing_runtime_allows_only_offline_commands() {
        let dir = TestDir::new("missing-runtime");
        let runtime = dir.path().join("missing");
        let output = run_bash(dir.path(), &[])
            .run(
                &runtime,
                RunBashArgs {
                    command: "test -z \"$http_proxy\" && echo offline".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(output, "```\noffline\n```");

        let tool = run_bash(dir.path(), &["example.org"]);
        let error = tool
            .run(
                &runtime,
                RunBashArgs {
                    command: "touch marker".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("runtime directory does not exist"),
            "{error}"
        );
        assert!(!tool.workspace.join("marker").exists());
        assert!(!runtime.exists());
    }

    #[tokio::test]
    async fn isolation_failures_do_not_run_the_command_or_bind_egress() {
        let dir = TestDir::new("isolation");
        let tool = run_bash(dir.path(), &["example.org"]);
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "not a directory").unwrap();
        for (runtime, reason) in [(file, "must be a directory"), (alias, "must not overlap")] {
            let error = tool
                .run(
                    &runtime,
                    RunBashArgs {
                        command: "touch marker".into(),
                    },
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
            assert!(!tool.workspace.join("marker").exists());
            assert!(!runtime.join("johnnie").exists());
        }
    }

    #[tokio::test]
    async fn a_relay_startup_failure_does_not_run_the_command() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new("relay-dead");
        let dead_socat = dir.path().join("socat");
        std::fs::write(
            &dead_socat,
            "#!/bin/sh\necho 'relay startup failed' >&2\nexit 1\n",
        )
        .expect("the stub socat is written");
        std::fs::set_permissions(&dead_socat, std::fs::Permissions::from_mode(0o755))
            .expect("the stub socat stands where the payload will seek it");
        let output = tokio::process::Command::new("bash")
            .arg("-c")
            .args([RELAY_SCRIPT, "run_bash", "127.0.0.1", "0", "/unused"])
            .args([PROXY_PROBE_HOST, RELAY_READY])
            .arg(RUN_BASH_TIMEOUT.as_secs().to_string())
            .arg("echo command-ran; exit 17")
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    dir.path().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .output()
            .await
            .expect("the relay script runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(stderr.contains("no readiness response"), "{stderr}");
        assert!(stderr.contains("relay startup failed"), "{stderr}");
    }

    #[tokio::test]
    async fn sandbox_run_mount_is_read_only_and_workspace_is_writable() {
        let dir = TestDir::new("readonly-run");
        let tool = run_bash(dir.path(), &[]);
        let output = tool
            .run(
                &runtime(dir.path()),
                RunBashArgs {
                    command: "! touch /run/marker 2>/dev/null && touch /tmp/marker".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(output, "Command executed successfully.");
        assert!(tool.workspace.join("marker").is_file());
    }

    #[tokio::test]
    async fn concurrent_sandboxes_keep_their_own_workspaces() {
        let (a, b) = (TestDir::new("twin-a"), TestDir::new("twin-b"));
        let (twin_a, twin_b) = (run_bash(a.path(), &[]), run_bash(b.path(), &[]));
        let (ra, rb) = (runtime(a.path()), runtime(b.path()));
        let (out_a, out_b) = tokio::join! {
            twin_a.run(&ra, RunBashArgs {
                command: "touch marker; stat -c %i /tmp".to_string(),
            }),
            twin_b.run(&rb, RunBashArgs {
                command: "touch marker; stat -c %i /tmp".to_string(),
            }),
        };
        let inode = |out: &Result<String, ToolExecutionError>| {
            out.as_ref()
                .expect("a sandbox runs")
                .chars()
                .filter(char::is_ascii_digit)
                .collect::<String>()
        };
        let (inode_a, inode_b) = (inode(&out_a), inode(&out_b));
        assert!(
            !inode_a.is_empty() && !inode_b.is_empty(),
            "{out_a:?} / {out_b:?}"
        );
        assert_ne!(
            inode_a, inode_b,
            "concurrent sandboxes must not share a /tmp"
        );
        assert!(
            twin_a.workspace.join("marker").exists(),
            "the twin saw its own workspace"
        );
        assert!(
            twin_b.workspace.join("marker").exists(),
            "the twin saw its own workspace"
        );
    }

    #[tokio::test]
    async fn a_sandbox_cannot_connect_directly_to_the_host() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let rule = format!("127.0.0.1:{port}");
        let dir = TestDir::new("direct-tcp");
        let runtime = runtime(dir.path());
        for rules in [&[][..], &[rule.as_str()]] {
            let output = run_bash(dir.path(), rules)
                .run(
                    &runtime,
                    RunBashArgs {
                        command: format!(
                            "if {{ exec 3<>/dev/tcp/127.0.0.1/{port}; }} 2>/dev/null; \
                             then echo OPEN; else echo BLOCKED; fi"
                        ),
                    },
                )
                .await
                .unwrap();
            assert_eq!(output, "```\nBLOCKED\n```", "rules: {rules:?}");
        }
    }

    #[tokio::test]
    async fn a_hung_command_returns_a_timeout() {
        let dir = TestDir::new("timeout");
        let workspace = dir.path().join("w");
        std::fs::create_dir(&workspace).unwrap();
        let child = spawn_sandbox("sleep 30", &workspace, Some(&runtime(dir.path())), None)
            .expect("the sandbox runs");
        let outcome = wait_for_command(child, None, Duration::from_millis(200)).await;
        let err = outcome.expect_err("a hung command must be timed out");
        assert!(err.to_string().contains("timeout"), "{err}");
    }

    #[tokio::test]
    async fn offline_command_starting_with_dash_is_not_parsed_as_bash_flag() {
        let dir = TestDir::new("dash-cmd");
        let output = run_bash(dir.path(), &[])
            .run(
                &runtime(dir.path()),
                RunBashArgs {
                    command: "--version".into(),
                },
            )
            .await
            .unwrap();
        assert!(output.starts_with("Command failed,"), "{output}");
        assert!(output.contains("command not found"), "{output}");
    }
}
