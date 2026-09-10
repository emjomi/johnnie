use std::{
    fs, io,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Result;
use futures::StreamExt;
use johnnie::{Outgoing, root_path};
use rig::{
    agent::AgentBuilder,
    message::ToolResultContent,
    prelude::*,
    providers::openai,
    streaming::{StreamedAssistantContent, StreamedUserContent},
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{channels::Channel, tools};

const PREAMBLE: &str = "You are Johnnie, a meticulous, concise, and consistent agent. You value uniformity and simplicity. Your answers often carry a touch of deep, slightly dark humor, used sparingly and tastefully.";

const SESSION_IDLE_TIMEOUT: Duration = Duration::from_mins(15);

type Agent = rig::agent::Agent<openai::CompletionModel>;

/// One conversation over a channel: a dedicated agent, message history, and
/// a `run_bash` `/tmp` dir (uuid-named under the private root). The dir
/// outlives the session, until the system sweeps `/tmp`.
pub struct Session<C: Channel> {
    agent: Agent,
    channel: C,
    tmp_dir: PathBuf,
    history: Vec<Message>,
    last_turn: Option<Instant>,
}

impl<C: Channel> Session<C> {
    /// Creates the session; `run_bash` creates the tmp dir on first call.
    pub fn new(client: openai::CompletionsClient, model: String, channel: C) -> Result<Self> {
        let tmp_dir = root_path()?.join(Uuid::new_v4().to_string());
        let agent = AgentBuilder::new(client.completion_model(model))
            .preamble(PREAMBLE)
            .tool(tools::run_bash::RunBash::new(tmp_dir.clone()))
            .tool(tools::web_fetch::WebFetch)
            .tool(tools::web_search::WebSearch)
            .default_max_turns(100)
            .build();
        Ok(Self {
            agent,
            channel,
            tmp_dir,
            history: Vec::new(),
            last_turn: None,
        })
    }

    /// Serves the channel until the client disconnects.
    pub async fn serve(mut self) -> Result<()> {
        loop {
            let Some(text) = self.channel.recv().await? else {
                break;
            };
            self.reset_if_idle().await;
            self.turn(&text).await?;
            // a channel that can't deliver a turn must not take the daemon down
            if let Err(err) = self.channel.end_turn().await {
                warn!("end_turn failed ({err:#})");
            }
            self.last_turn = Some(Instant::now());
        }
        Ok(())
    }

    /// Clears history and the tmp dir together after the idle timeout;
    /// `run_bash` recreates the dir on demand.
    async fn reset_if_idle(&mut self) {
        if self
            .last_turn
            .is_none_or(|time| time.elapsed() < SESSION_IDLE_TIMEOUT)
        {
            return;
        }
        let tmp_dir = self.tmp_dir.clone();
        let outcome = tokio::task::spawn_blocking(move || fs::remove_dir_all(&tmp_dir))
            .await
            .unwrap_or_else(|err| Err(io::Error::other(err)));
        if let Err(err) = outcome
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!("failed to clear session tmp ({err})");
            // a partial reset would desync history from tmp: keep both
            return;
        }
        self.history.clear();
        info!("cleared history and session tmp after idle timeout");
    }

    async fn turn(&mut self, text: &str) -> Result<()> {
        let mut stream = self.agent.stream_chat(text, &self.history).await;
        while let Some(item) = stream.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(content)) => match content {
                    StreamedAssistantContent::Text(text) => {
                        self.channel.send(Outgoing::Text(text.text)).await?;
                    }
                    StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                        self.channel.send(Outgoing::Reasoning(reasoning)).await?;
                    }
                    StreamedAssistantContent::ToolCall { tool_call, .. } => {
                        info!(
                            "tool call {} {}",
                            tool_call.function.name, tool_call.function.arguments
                        );
                        self.channel
                            .send(Outgoing::ToolCall {
                                name: tool_call.function.name,
                                args: tool_call.function.arguments.to_string(),
                            })
                            .await?;
                    }
                    _ => {}
                },
                Ok(MultiTurnStreamItem::StreamUserItem(StreamedUserContent::ToolResult {
                    tool_result,
                    ..
                })) => {
                    let output = tool_result
                        .content
                        .iter()
                        .map(|item| match item {
                            ToolResultContent::Text(text) => text.text.clone(),
                            ToolResultContent::Json { value } => value.to_string(),
                            _ => String::new(),
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.channel.send(Outgoing::ToolResult { output }).await?;
                }
                Ok(MultiTurnStreamItem::FinalResponse(response)) => {
                    self.history.extend(response.messages.unwrap_or_default());
                }
                Err(err) => warn!("turn failed ({err})"),
                _ => {}
            }
        }
        Ok(())
    }
}
