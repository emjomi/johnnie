use anyhow::Result;
use johnnie::Outgoing;

pub mod oneshot;
pub mod socket;
pub mod telegram;

// internal trait with no external users, hence `async_fn_in_trait`
#[allow(async_fn_in_trait)]
pub trait Channel: Send {
    // `Ok(None)` hangs the channel up and ends the session
    async fn recv(&mut self) -> Result<Option<String>>;
    async fn send(&mut self, event: Outgoing) -> Result<()>;
    async fn end_turn(&mut self) -> Result<()>;
}
