use anyhow::Result;

pub mod cli;
pub mod telegram;

#[derive(Debug)]
pub enum Outgoing {
    Reasoning(String),
    Text(String),
    ToolCall { name: String, args: String },
    ToolResult { output: String },
}

#[allow(async_fn_in_trait)] // internal trait, no external users
pub trait Channel: Send {
    async fn recv(&mut self) -> Result<Option<String>>;
    async fn send(&mut self, event: Outgoing) -> Result<()>;
    async fn flush(&mut self) -> Result<()>;
}
