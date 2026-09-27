use std::{
    io,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Result;
use futures::StreamExt;
use johnnie::{Outgoing, workspace_path};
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
    tools::ToolName,
};

const SESSION_IDLE_TIMEOUT: Duration = Duration::from_mins(15);
const MAX_TURNS: usize = 1000;

/// One conversation over a channel: a dedicated agent, message history, and a
/// workspace named by its `id` under the private root (the `run_bash` `/tmp`
/// dir). The dir outlives the session, until the system sweeps `/tmp`
/// or this session's idle reset clears it.
pub struct Session<C: Channel> {
    id: String,
    agent: Agent,
    channel: C,
    workspace: PathBuf,
    history: Vec<Message>,
    last_turn: Option<Instant>,
    compaction: Compaction,
}

impl<C: Channel> Session<C> {
    /// `id` names the session's workspace under the private root: `None` mints
    /// a uuid, `Some` shares the named workspace (`spawn_agent` passes the
    /// parent's id, a job passes its name). `run_bash` creates the dir on
    /// first call. `depth` is the session's generation (`0` is the daemon's
    /// own).
    pub async fn new<M>(
        id: Option<String>,
        model: M,
        context_size: u64,
        channel: C,
        preamble: &str,
        tools: impl IntoIterator<Item = ToolName>,
        depth: usize,
    ) -> Result<Self>
    where
        M: CompletionModel + Clone + Send + Sync + 'static,
    {
        let id = id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let workspace = workspace_path(&id)?;
        // the tool server is assembled by hand so the agent's own registry is
        // the single source of its tool definitions: the summary request keeps
        // the agent's prefix to stay a cheap prefill
        let tool_handle = tools
            .into_iter()
            .fold(ToolServer::new(), |server, name| {
                server.portable_dynamic_tool(name.into_tool(
                    &id,
                    workspace.clone(),
                    &model,
                    context_size,
                    depth,
                ))
            })
            .run();
        let compactor = Compactor::new(
            model.clone(),
            context_size,
            preamble,
            tool_handle.get_tool_defs(None).await?,
        );
        let compaction = compactor.handle();
        let agent = AgentBuilder::new(model)
            .preamble(preamble)
            .tool_server_handle(tool_handle)
            .default_max_turns(MAX_TURNS)
            .add_hook(compactor)
            .build();

        Ok(Self {
            id,
            agent,
            channel,
            workspace,
            history: Vec::new(),
            last_turn: None,
            compaction,
        })
    }

    /// Serves the channel until the client disconnects, then hands it back.
    #[tracing::instrument(name = "session", skip_all, fields(id = %self.id))]
    pub async fn serve(mut self) -> Result<C> {
        loop {
            let Some(text) = self.channel.recv().await? else {
                return Ok(self.channel);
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
    }

    fn is_idle(&self) -> bool {
        self.last_turn
            .is_some_and(|time| time.elapsed() >= SESSION_IDLE_TIMEOUT)
    }

    async fn reset(&mut self) {
        // only an owning session gets here: a subagent shares its parent's dir
        // and its Oneshot channel never goes idle
        if let Err(err) = tokio::fs::remove_dir_all(&self.workspace).await
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!("failed to clear {} ({err:#})", self.workspace.display());
            // a partial reset would desync history from tmp: keep both
            return;
        }
        self.history.clear();
        self.compaction.reset();
        info!(
            "cleared history and {} after idle timeout",
            self.workspace.display()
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
