use anyhow::Result;
use johnnie::Outgoing;

pub mod oneshot;
pub mod socket;
pub mod telegram;

#[allow(async_fn_in_trait)] // internal trait, no external users
pub trait Channel: Send {
    /// The next user message; `Ok(None)` hangs the channel up: the session
    /// ends and hands the channel back (a socket EOF, a Telegram `/new`).
    async fn recv(&mut self) -> Result<Option<String>>;
    async fn send(&mut self, event: Outgoing) -> Result<()>;
    async fn end_turn(&mut self) -> Result<()>;
}
