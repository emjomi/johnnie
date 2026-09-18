use std::{
    io,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Result;
use futures::StreamExt;
use johnnie::{Outgoing, root_path};
use rig::{
    agent::{Agent, AgentBuilder},
    completion::CompletionModel,
    message::ToolResultContent,
    prelude::*,
    streaming::{StreamedAssistantContent, StreamedUserContent},
    tool::server::ToolServer,
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    channels::Channel,
    compaction::{Compaction, Compactor},
    tools,
};

const PREAMBLE: &str = "You are Johnnie, a meticulous, concise, and consistent agent. You value uniformity and simplicity.";
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_mins(15);
const MAX_TURNS: usize = 1000;

/// One conversation over a channel: a dedicated agent, message history, and
/// a `run_bash` `/tmp` dir (uuid-named under the private root). The dir
/// outlives the session, until the system sweeps `/tmp`.
pub struct Session<C: Channel> {
    agent: Agent,
    channel: C,
    tmp_dir: PathBuf,
    history: Vec<Message>,
    last_turn: Option<Instant>,
    compaction: Compaction,
}

impl<C: Channel> Session<C> {
    /// Creates the session; `run_bash` creates the tmp dir on first call.
    pub async fn new<M>(model: M, channel: C, context_size: u64) -> Result<Self>
    where
        M: CompletionModel + Clone + Send + Sync + 'static,
    {
        let tmp_dir = root_path()?.join(Uuid::new_v4().to_string());
        // the tool server is assembled by hand so the agent's own registry is
        // the single source of its tool definitions: the summary request keeps
        // the agent's prefix to stay a cheap prefill
        let tool_handle = ToolServer::new()
            .tool(tools::run_bash::RunBash::new(tmp_dir.clone()))
            .tool(tools::web_fetch::WebFetch)
            .tool(tools::web_search::WebSearch)
            .run();
        let compactor = Compactor::new(
            model.clone(),
            context_size,
            PREAMBLE,
            tool_handle.get_tool_defs(None).await?,
        );
        let compaction = compactor.handle();
        let agent = AgentBuilder::new(model)
            .preamble(PREAMBLE)
            .tool_server_handle(tool_handle)
            .default_max_turns(MAX_TURNS)
            .add_hook(compactor)
            .build();

        Ok(Self {
            agent,
            channel,
            tmp_dir,
            history: Vec::new(),
            last_turn: None,
            compaction,
        })
    }

    /// Serves the channel until the client disconnects.
    pub async fn serve(mut self) -> Result<()> {
        loop {
            let Some(text) = self.channel.recv().await? else {
                break;
            };

            if self.is_idle() {
                self.reset().await;
            }

            self.turn(&text).await?;

            // a channel that can't deliver a turn must not take the daemon down
            if let Err(err) = self.channel.end_turn().await {
                warn!("end_turn failed ({err:#})");
            }

            self.last_turn = Some(Instant::now());
        }
        Ok(())
    }

    fn is_idle(&self) -> bool {
        self.last_turn
            .is_some_and(|time| time.elapsed() >= SESSION_IDLE_TIMEOUT)
    }

    async fn reset(&mut self) {
        if let Err(err) = tokio::fs::remove_dir_all(&self.tmp_dir).await
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!("failed to clear {} ({err:#})", self.tmp_dir.display());
            // a partial reset would desync history from tmp: keep both
            return;
        }
        self.history.clear();
        self.compaction.reset();
        info!(
            "cleared history and {} after idle timeout",
            self.tmp_dir.display()
        );
    }

    async fn turn(&mut self, text: &str) -> Result<()> {
        // a turn that died without its final response left nothing but the summary
        // it made, if any; it is what keeps the next turn in the window
        if let Some(history) = self.compaction.stale_history() {
            self.history = history;
        }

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
                    self.channel.send(Outgoing::ToolResult(output)).await?;
                }
                Ok(MultiTurnStreamItem::FinalResponse(response)) => {
                    let run = response.messages.unwrap_or_default();
                    if let Some(compacted) = self.compaction.take() {
                        self.history = compacted.persisted(self.history.len(), run);
                    } else {
                        self.history.extend(run);
                    }
                }
                Err(err) => warn!("turn failed ({err:#})"),
                _ => {}
            }

            // a summary the hook made along the way goes to the channel,
            // rendered where in the turn it happened
            for summary in self.compaction.take_notices() {
                self.channel.send(Outgoing::Compacting(summary)).await?;
            }
        }
        Ok(())
    }
}
