use std::{future::Future, fs, io, os::unix::fs::PermissionsExt, time::Duration};

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tracing::{info, warn};

use johnnie::{Outgoing, TURN_END, socket_path};

use super::Channel;

/// Binds the daemon socket (see [`bind`]) and accepts connections forever,
/// running `make_session` in one task per connection; session errors are
/// logged except client hangups. Only a bind failure returns `Err`.
pub async fn serve<F, Fut>(make_session: F) -> Result<()>
where
    F: Fn(Socket) -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let listener = bind()?;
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
                warn!("accept failed ({err})");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Binds the daemon's socket at [`socket_path`]: a private dir, mode 0600,
/// and never at the expense of a live listener.
fn bind() -> Result<UnixListener> {
    let path = socket_path()?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if parent.exists() {
            // not ours to re-permission: require it to already deny group/world
            // writes (only the write bit lets an attacker swap the socket;
            // an unwritable dir fails the bind with EACCES; root bypasses this)
            let mode = parent
                .metadata()
                .with_context(|| format!("stat {}", parent.display()))?
                .permissions()
                .mode();
            if mode & 0o022 != 0 {
                anyhow::bail!(
                    "socket dir {} is group/world-writable; deny group and world writes",
                    parent.display()
                );
            }
        } else {
            // chmod before bind closes the bind-to-chmod window (bind creates
            // 0777 & ~umask); an attacker-pre-created dir EPERMs here
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("lock down {}", parent.display()))?;
        }
    }
    // the dir is provably ours, so a live listener can only be another instance
    if std::os::unix::net::UnixStream::connect(&path).is_ok() {
        anyhow::bail!("another johnnie is already listening on {}", path.display());
    }
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("remove old socket {}", path.display()));
        }
    }
    let listener = UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod {}", path.display()))?;
    info!("listening on {}", path.display());
    Ok(listener)
}

/// A client hanging up mid-turn is routine, not a channel failure.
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
                return Ok(None); // EOF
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
