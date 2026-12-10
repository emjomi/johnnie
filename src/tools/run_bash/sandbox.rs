use std::{
    collections::VecDeque,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use johnnie::home;
use rig::tool::ToolExecutionError;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    net::unix::pipe::{self, Receiver},
    process::Child,
};

use super::proxy::{Egress, PROXY_PROBE_HOST};
use crate::tools::{SANDBOX_WORKSPACE, TOOL_OUTPUT_LIMIT};

const SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

// Hide host sockets under /run, but keep removable media visible.
const MEDIA_DIR: &str = "/run/media";

pub(super) const RELAY_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128);
const EGRESS_DIR: &str = "/run/egress";
const EGRESS_SOCKET: &str = "/run/egress/egress.sock";
const RELAY_SCRIPT: &str = include_str!("relay.sh");

pub(super) struct Sandbox {
    child: Child,
    output: Receiver,
    readiness: Option<Receiver>,
    timeout: Duration,
}

impl Sandbox {
    pub(super) async fn spawn(
        command: &str,
        workspace: &Path,
        runtime: Option<&Path>,
        egress: Option<&Egress>,
        timeout: Duration,
    ) -> io::Result<Self> {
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
        if tokio::fs::metadata(media_dir)
            .await
            .is_ok_and(|meta| meta.is_dir())
            && !runtime.is_some_and(|path| media_dir.starts_with(path))
        {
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
        let readiness = if egress.is_some() {
            let (tx, rx) = pipe::pipe()?;
            // child writes '1' to fd 0 when the relay is ready
            sandbox.stdin(Stdio::from(tx.into_blocking_fd()?));
            sandbox
                .args([RELAY_SCRIPT, "run_bash"])
                .arg(RELAY_ADDR.ip().to_string())
                .arg(RELAY_ADDR.port().to_string())
                .args([EGRESS_SOCKET, PROXY_PROBE_HOST])
                .arg(format!("{:.3}", timeout.as_secs_f64()));
            Some(rx)
        } else {
            sandbox.stdin(Stdio::null());
            None
        };
        sandbox.arg(command);
        let (tx, output) = pipe::pipe()?;
        let out_fd = tx.into_blocking_fd()?;
        let err_fd = out_fd.try_clone()?;
        let child = sandbox
            .stdout(Stdio::from(out_fd))
            .stderr(Stdio::from(err_fd))
            // killing bwrap tears down the PID namespace and its process tree
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self {
            child,
            output,
            readiness,
            timeout,
        })
    }

    pub(super) async fn wait_for_command(
        self,
        egress: Option<&Egress>,
    ) -> Result<String, ToolExecutionError> {
        let Self {
            mut child,
            output,
            readiness,
            timeout,
        } = self;
        let mut tail = Tail::default();
        // Updated in-place so a timeout still sees whether the relay became ready.
        let mut relay_ok = readiness.is_none();
        let confirm_readiness = async {
            if let Some(mut pipe) = readiness {
                let mut byte = [0];
                relay_ok = pipe
                    .read(&mut byte)
                    .await
                    .is_ok_and(|n| n == 1 && byte[0] == b'1');
            }
        };

        let result = tokio::time::timeout(timeout, async {
            let run = async {
                let (status, read_res, ()) =
                    tokio::join!(child.wait(), tail.read_from(output), confirm_readiness);
                read_res?;
                status
            };
            match egress {
                None => run.await,
                // dropping the proxy future also closes its active connections
                Some(egress) => tokio::select! {
                    res = run => res,
                    never = egress.serve_connections() => never,
                },
            }
        })
        .await;

        match result {
            Ok(Ok(status)) if !relay_ok => Err(ToolExecutionError::other(tail.with_prefix(
                format!("run_bash failed before proxy became ready ({status})."),
            ))),
            Ok(Ok(status)) => Ok(format_command_output(status, tail)),
            Ok(Err(err)) => Err(ToolExecutionError::from_error(err)),
            Err(_) => Err(format_timeout(relay_ok, timeout, tail)),
        }
    }
}

fn runtime_needs_mask(runtime: &Path) -> bool {
    // /tmp is replaced by the workspace; /run is empty except for media
    !runtime.starts_with(SANDBOX_WORKSPACE)
        && (!runtime.starts_with("/run") || runtime.starts_with(MEDIA_DIR))
}

// Every UTF-8 character is at most 4 bytes (and invalid bytes produce 1
// replacement char per invalid sequence), so keeping 4x bytes covers
// `TOOL_OUTPUT_LIMIT + 1` characters even if the cut splits a leading
// multi-byte sequence.
const TAIL_BYTES_LIMIT: usize = (TOOL_OUTPUT_LIMIT + 1) * 4;

#[derive(Default)]
struct Tail(VecDeque<u8>);

impl Tail {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= TAIL_BYTES_LIMIT {
            self.0.clear();
            self.0.extend(&chunk[chunk.len() - TAIL_BYTES_LIMIT..]);
            return;
        }
        let excess = (self.0.len() + chunk.len()).saturating_sub(TAIL_BYTES_LIMIT);
        if excess > 0 {
            self.0.drain(..excess);
        }
        self.0.extend(chunk);
    }

    fn render(mut self) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let decoded = String::from_utf8_lossy(self.0.make_contiguous());
        let cut = decoded
            .char_indices()
            .rev()
            .nth(TOOL_OUTPUT_LIMIT - 1)
            .map(|(idx, _)| idx);
        let text = &decoded[cut.unwrap_or(0)..];
        let body_fence = if text.ends_with('\n') { "```" } else { "\n```" };
        Some(if cut.is_some_and(|idx| idx > 0) {
            format!(
                "Showing the last {TOOL_OUTPUT_LIMIT} characters of the output:\n\n```\n{text}{body_fence}"
            )
        } else {
            format!("```\n{text}{body_fence}")
        })
    }

    fn with_prefix(self, prefix: String) -> String {
        match self.render() {
            Some(content) => format!("{prefix}\n\n{content}"),
            None => prefix,
        }
    }

    async fn read_from(&mut self, mut pipe: impl AsyncRead + Unpin) -> io::Result<()> {
        let mut buf = [0u8; 8192];
        loop {
            let n = pipe.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            self.push(&buf[..n]);
        }
    }
}

fn format_timeout(relay_ok: bool, timeout: Duration, tail: Tail) -> ToolExecutionError {
    let secs = timeout.as_secs_f64();
    let prefix = if relay_ok {
        format!("Command killed after a {secs}s timeout.")
    } else {
        format!("run_bash timed out after {secs}s before proxy became ready.")
    };
    ToolExecutionError::timeout(tail.with_prefix(prefix))
}

fn format_command_output(status: ExitStatus, tail: Tail) -> String {
    if status.success() {
        return tail
            .render()
            .unwrap_or_else(|| "Command executed successfully.".to_string());
    }
    tail.with_prefix(format!("Command failed, {status}."))
}

#[cfg(test)]
mod tests {
    use super::super::SANDBOX_TIMEOUT;
    use super::*;
    use crate::test_utils::TestDir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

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
            .arg(PROXY_PROBE_HOST)
            .arg(SANDBOX_TIMEOUT.as_secs().to_string())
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
            .stdin(Stdio::null())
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
    async fn relay_requires_a_complete_probe_response() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new("relay-probe");
        let socat = dir.path().join("socat");
        std::fs::write(&socat, "#!/bin/sh\nexec /bin/sleep 5 2>/dev/null\n").unwrap();
        std::fs::set_permissions(&socat, std::fs::Permissions::from_mode(0o700)).unwrap();

        for complete in [false, true] {
            let listener = tokio::net::TcpListener::bind(SocketAddr::new(RELAY_ADDR.ip(), 0))
                .await
                .unwrap();
            let port = listener.local_addr().unwrap().port().to_string();
            let probe = async {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    while stream.read_line(&mut line).await.unwrap() != 0 && line != "\r\n" {
                        line.clear();
                    }
                    let response = if complete {
                        &b"HTTP/1.1 204 No Content\r\n\r\n"[..]
                    } else {
                        &b"HTTP/1.1 204 No Content\r\n"[..]
                    };
                    stream.get_mut().write_all(response).await.unwrap();
                }
            };

            let (tx, readiness) = pipe::pipe().unwrap();
            let (out, output) = pipe::pipe().unwrap();
            let out = out.into_blocking_fd().unwrap();
            let child = tokio::process::Command::new("bash")
                .args([
                    "-c",
                    RELAY_SCRIPT,
                    "run_bash",
                    "127.0.0.1",
                    &port,
                    "/unused",
                ])
                .args([
                    PROXY_PROBE_HOST,
                    "1",
                    "read -r line || echo stdin-eof; exit 17",
                ])
                .env("PATH", format!("{}:{SANDBOX_PATH}", dir.path().display()))
                .stdin(Stdio::from(tx.into_blocking_fd().unwrap()))
                .stderr(Stdio::from(out.try_clone().unwrap()))
                .stdout(Stdio::from(out))
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let sandbox = Sandbox {
                child,
                output,
                readiness: Some(readiness),
                timeout: Duration::from_secs(10),
            };
            let result = tokio::select! {
                result = sandbox.wait_for_command(None) => result,
                () = probe => unreachable!(),
            };

            if complete {
                assert_eq!(
                    result.unwrap(),
                    "Command failed, exit status: 17.\n\n```\nstdin-eof\n```"
                );
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("before proxy became ready"), "{error}");
                assert!(error.contains("no readiness response"), "{error}");
                assert!(!error.contains("stdin-eof"), "{error}");
            }
        }
    }

    #[tokio::test]
    async fn a_hung_command_returns_a_timeout_with_partial_output() {
        let dir = TestDir::new("timeout");
        let workspace = dir.path().join("w");
        std::fs::create_dir(&workspace).unwrap();
        let sandbox = Sandbox::spawn(
            "printf 'partial'; sleep 30",
            &workspace,
            None,
            None,
            Duration::from_secs(1),
        )
        .await
        .expect("the sandbox runs");
        let outcome = sandbox.wait_for_command(None).await;
        let err = outcome.expect_err("a hung command must be timed out");
        let msg = err.to_string();
        assert!(msg.contains("timeout"), "{msg}");
        assert!(msg.contains("partial"), "{msg}");
    }

    fn truncated_tail_body(rendered: &str) -> &str {
        rendered
            .strip_prefix(&format!(
                "Showing the last {TOOL_OUTPUT_LIMIT} characters of the output:\n\n```\n"
            ))
            .and_then(|s| s.strip_suffix("\n```"))
            .expect("truncated tail")
    }

    #[test]
    fn tail_handles_empty_whitespace_and_exact_limit() {
        let mut empty = Tail::default();
        empty.push(b"");
        assert_eq!(
            format_command_output(ExitStatus::default(), empty),
            "Command executed successfully."
        );

        let mut blank = Tail::default();
        blank.push(b"   \n\t\n");
        assert_eq!(
            format_command_output(ExitStatus::default(), blank),
            "```\n   \n\t\n```"
        );

        let mut exact = Tail::default();
        exact.push(&vec![b'a'; TOOL_OUTPUT_LIMIT]);
        assert_eq!(
            format_command_output(ExitStatus::default(), exact),
            format!("```\n{}\n```", "a".repeat(TOOL_OUTPUT_LIMIT))
        );
    }

    #[test]
    fn tail_truncates_to_last_chars_preserving_trailing_whitespace() {
        let mut chunked = Tail::default();
        chunked.push(&vec![b'a'; TOOL_OUTPUT_LIMIT]);
        chunked.push(b"\nTAIL_END");
        let rendered = format_command_output(ExitStatus::default(), chunked);
        assert!(rendered.starts_with(&format!(
            "Showing the last {TOOL_OUTPUT_LIMIT} characters of the output:\n\n```\n"
        )));
        assert!(rendered.ends_with("\nTAIL_END\n```"), "{rendered}");

        let mut exact_then_more = Tail::default();
        exact_then_more.push(&vec![b'a'; TOOL_OUTPUT_LIMIT]);
        exact_then_more.push(b"Z");
        let rendered = format_command_output(ExitStatus::default(), exact_then_more);
        let body = truncated_tail_body(&rendered);
        assert_eq!(body.chars().count(), TOOL_OUTPUT_LIMIT);
        assert!(body.ends_with('Z'), "{body}");

        let mut trailing_ws = Tail::default();
        trailing_ws.push(b"useful");
        trailing_ws.push(&vec![b'\n'; TOOL_OUTPUT_LIMIT + 100]);
        assert_eq!(
            format_command_output(ExitStatus::default(), trailing_ws),
            format!(
                "Showing the last {TOOL_OUTPUT_LIMIT} characters of the output:\n\n```\n{}```",
                "\n".repeat(TOOL_OUTPUT_LIMIT)
            )
        );
    }

    #[test]
    fn tail_truncates_on_utf8_boundaries_and_invalid_bytes() {
        let mut single = Tail::default();
        let huge = format!("head-{}", "я".repeat(TOOL_OUTPUT_LIMIT));
        single.push(huge.as_bytes());
        assert_eq!(
            format_command_output(ExitStatus::default(), single),
            format!(
                "Showing the last {TOOL_OUTPUT_LIMIT} characters of the output:\n\n```\n{}\n```",
                "я".repeat(TOOL_OUTPUT_LIMIT)
            )
        );

        let mut binary = Tail::default();
        binary.push(&vec![0xFF; TOOL_OUTPUT_LIMIT + 10]);
        let rendered = format_command_output(ExitStatus::default(), binary);
        let body = truncated_tail_body(&rendered);
        assert_eq!(body.chars().count(), TOOL_OUTPUT_LIMIT);

        // A multi-byte character spanning the slice cut boundary does not
        // leave replacement characters in the retained tail.
        let mut split_boundary = Tail::default();
        let prefix = "x".repeat(TAIL_BYTES_LIMIT);
        let payload = [
            prefix.as_bytes(),
            "😀".as_bytes(),
            vec![b'b'; TOOL_OUTPUT_LIMIT].as_slice(),
        ]
        .concat();
        split_boundary.push(&payload);
        let rendered = format_command_output(ExitStatus::default(), split_boundary);
        assert_eq!(
            rendered,
            format!(
                "Showing the last {TOOL_OUTPUT_LIMIT} characters of the output:\n\n```\n{}\n```",
                "b".repeat(TOOL_OUTPUT_LIMIT)
            )
        );
    }

    #[test]
    fn timeout_message_distinguishes_relay_startup_from_command_timeout() {
        let mut tail = Tail::default();
        tail.push(b"socat stderr");
        let relay_err = format_timeout(false, Duration::from_secs(600), tail);
        assert_eq!(relay_err.kind(), rig::tool::ToolErrorKind::Timeout);
        let msg = relay_err.to_string();
        assert!(msg.contains("before proxy became ready"), "{msg}");
        assert!(msg.contains("600s"), "{msg}");
        assert!(msg.contains("socat stderr"), "{msg}");

        let cmd_err = format_timeout(true, Duration::from_secs(600), Tail::default());
        assert_eq!(cmd_err.kind(), rig::tool::ToolErrorKind::Timeout);
        assert_eq!(cmd_err.to_string(), "Command killed after a 600s timeout.");

        let subsec_err = format_timeout(true, Duration::from_millis(200), Tail::default());
        assert_eq!(
            subsec_err.to_string(),
            "Command killed after a 0.2s timeout."
        );
    }

    #[tokio::test]
    async fn tail_preserves_multibyte_chars_across_reads() {
        let emoji = "😀".as_bytes();
        let reader = tokio::io::AsyncReadExt::chain(
            io::Cursor::new([vec![b'a'; TOOL_OUTPUT_LIMIT].as_slice(), &emoji[..2]].concat()),
            io::Cursor::new(&emoji[2..]),
        );
        let mut tail = Tail::default();
        tail.read_from(reader).await.unwrap();
        let rendered = tail.render().unwrap();
        assert!(rendered.ends_with("😀\n```"), "{rendered}");
        assert!(!rendered.contains('\u{FFFD}'), "{rendered}");
    }
}
