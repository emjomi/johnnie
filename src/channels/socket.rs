use std::{fs::Permissions, future::Future, io, os::unix::fs::PermissionsExt, time::Duration};

use anyhow::{Context, Result};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};
use tracing::{info, warn};

use johnnie::{Outgoing, TURN_END, runtime_path, socket_path};

use super::Channel;

pub async fn serve<F, Fut>(make_session: F) -> Result<()>
where
    F: Fn(Socket) -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let listener = bind().await?;
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let session = make_session(Socket::new(stream));
                tokio::spawn(async move {
                    if let Err(err) = session.await
                        && !is_disconnect(&err)
                    {
                        warn!("session failed ({err:#})");
                    }
                });
            }
            Err(err) => {
                warn!("accept failed ({err:#})");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn bind() -> Result<UnixListener> {
    let dir = runtime_path()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .await
        .with_context(|| format!("create runtime dir {}", dir.display()))?;
    let path = socket_path()?;
    // the socket path is per-user, so a live listener can only be another instance
    if UnixStream::connect(&path).await.is_ok() {
        anyhow::bail!("another johnnie is already listening on {}", path.display());
    }
    if let Err(err) = fs::remove_file(&path).await
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(err).with_context(|| format!("remove old socket {}", path.display()));
    }
    let listener = UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
    fs::set_permissions(&path, Permissions::from_mode(0o600))
        .await
        .with_context(|| format!("chmod {}", path.display()))?;
    info!("listening on {}", path.display());
    Ok(listener)
}

// a client hanging up mid-turn is expected, not a channel failure
fn is_disconnect(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<io::Error>().is_some_and(|err| {
            matches!(
                err.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            )
        })
    })
}

pub struct Socket {
    stream: BufReader<UnixStream>,
}

impl Socket {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream: BufReader::new(stream),
        }
    }
}

impl Channel for Socket {
    async fn recv(&mut self) -> Result<Option<String>> {
        loop {
            let mut line = String::new();
            if self.stream.read_line(&mut line).await? == 0 {
                return Ok(None);
            }
            let text = line.trim().to_string();
            if !text.is_empty() {
                return Ok(Some(text));
            }
        }
    }

    async fn send(&mut self, event: Outgoing) -> Result<()> {
        let mut line = serde_json::to_string(&event)?;
        line.push('\n');
        self.stream.get_mut().write_all(line.as_bytes()).await?;
        Ok(())
    }

    async fn end_turn(&mut self) -> Result<()> {
        self.stream
            .get_mut()
            .write_all(format!("{TURN_END}\n").as_bytes())
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnects_are_recognized_even_when_wrapped() {
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::ConnectionReset] {
            let err = anyhow::Error::new(io::Error::new(kind, "gone"));
            assert!(is_disconnect(&err));
            assert!(is_disconnect(&err.context("send failed")));
        }
    }

    #[test]
    fn other_errors_are_not_disconnects() {
        for kind in [
            io::ErrorKind::WouldBlock,
            io::ErrorKind::NotFound,
            io::ErrorKind::UnexpectedEof,
        ] {
            let err = anyhow::Error::new(io::Error::new(kind, "x")).context("ctx");
            assert!(!is_disconnect(&err));
        }
        assert!(!is_disconnect(&anyhow::anyhow!("boom")));
    }
}
