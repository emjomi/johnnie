use std::path::PathBuf;

use anyhow::Result;
use futures::StreamExt;
use johnnie::{Outgoing, workspace_path};
use rig::{
    DynModel,
    agent::{Agent, AgentBuilder},
    message::ToolResultContent,
    operation::Completion,
    prelude::*,
    streaming::{Item, StreamEvent},
    tool::server::ToolServer,
};
use tracing::warn;
use uuid::Uuid;

use crate::{
    channels::Channel,
    compaction::{Compaction, Compactor},
    tools::{SessionFacts, ToolName},
};

const MAX_TURNS: usize = 1000;

/// One conversation over a channel: a dedicated agent, message history, and a
/// `run_bash` workspace (the sandbox's `/tmp`). Nothing ever deletes it.
/// The `id` is the session's own identity, minted at construction for the logs.
pub struct Session<C: Channel> {
    id: Uuid,
    agent: Agent,
    channel: C,
    history: Vec<Message>,
    compaction: Compaction,
}

impl<C: Channel> Session<C> {
    /// `workspace` is the session's `run_bash` dir: `None` derives one from a
    /// freshly minted uuid under `$XDG_STATE_HOME`/johnnie/sessions, `Some`
    /// shares an existing dir (`spawn_agent` passes the parent's workspace, a
    /// job a dir named after itself). The dir is created on the first
    /// `run_bash` call. `depth` is the session's generation (`0` is the
    /// daemon's own).
    pub fn new(
        channel: C,
        preamble: &str,
        model: DynModel<Completion>,
        context_size: u64,
        workspace: Option<PathBuf>,
        tools: impl IntoIterator<Item = ToolName>,
        depth: usize,
    ) -> Result<Self> {
        let id = Uuid::new_v4();
        let workspace = match workspace {
            Some(workspace) => workspace,
            None => workspace_path(&id.to_string())?,
        };
        // the tool server is assembled by hand so the agent's own registry is
        // the single source of its tool definitions: the summary request keeps
        // the agent's prefix to stay a cheap prefill
        let tools: Vec<ToolName> = tools.into_iter().collect();
        let facts = SessionFacts {
            workspace: &workspace,
            model: &model,
            context_size,
            depth,
            toolset: &tools,
        };
        let tool_handle = tools
            .iter()
            .fold(ToolServer::new(), |server, &name| {
                name.register(server, &facts)
            })
            .run();
        let compactor = Compactor::new(
            model.clone(),
            context_size,
            preamble,
            tool_handle.static_tool_defs(),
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
            history: Vec::new(),
            compaction,
        })
    }

    /// Serves the channel until it hangs up, then hands it back.
    #[tracing::instrument(name = "session", skip_all, fields(id = %self.id))]
    pub async fn serve(mut self) -> Result<C> {
        loop {
            let Some(text) = self.channel.recv().await? else {
                return Ok(self.channel);
            };

            self.turn(&text).await?;

            // a channel that can't deliver a turn must not take the daemon down
            if let Err(err) = self.channel.end_turn().await {
                warn!("end_turn failed ({err:#})");
            }
        }
    }

    async fn turn(&mut self, text: &str) -> Result<()> {
        if let Some(history) = self.compaction.stale_history() {
            self.history = history;
        }

        let mut stream = self.agent.prompt(text).history(&self.history).stream();
        while let Some(item) = stream.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(Item::Event(event))) => match event {
                    StreamEvent::Text { text, .. } => {
                        self.channel.send(Outgoing::Text(text)).await?;
                    }
                    StreamEvent::Reasoning { text, .. } => {
                        self.channel.send(Outgoing::Reasoning(text)).await?;
                    }
                    _ => {}
                },
                Ok(MultiTurnStreamItem::ToolCall { tool_call }) => {
                    // a malformed call keeps its raw text; show it, not the part rig parsed
                    let args = tool_call
                        .function
                        .invalid_arguments
                        .clone()
                        .unwrap_or_else(|| tool_call.function.arguments_value().to_string());
                    self.channel
                        .send(Outgoing::ToolCall {
                            id: tool_call.id.to_string(),
                            name: tool_call.function.name.to_string(),
                            args,
                        })
                        .await?;
                }
                Ok(MultiTurnStreamItem::ToolResult { tool_result }) => {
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
                    self.channel
                        .send(Outgoing::ToolResult {
                            id: tool_result.call.to_string(),
                            output,
                        })
                        .await?;
                }
                Ok(MultiTurnStreamItem::FinalResponse(response)) => {
                    let run = response.messages;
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

#[cfg(test)]
mod tests {
    use rig::test_utils::{MockCompletionModel, MockStreamEvent};
    use serde_json::json;

    use super::*;
    use crate::tools::ToolName;

    /// A channel that delivers its prompt once and records everything sent to it.
    #[derive(Default)]
    struct Recorder {
        prompt: Option<String>,
        events: Vec<Outgoing>,
    }

    impl Channel for Recorder {
        async fn recv(&mut self) -> Result<Option<String>> {
            Ok(self.prompt.take())
        }

        async fn send(&mut self, event: Outgoing) -> Result<()> {
            self.events.push(event);
            Ok(())
        }

        async fn end_turn(&mut self) -> Result<()> {
            Ok(())
        }
    }

    /// The tool runs as `spawn_agent` over its own `Oneshot`: the subagent
    /// consumes the scripted turn between the call and the parent's answer.
    #[tokio::test]
    async fn a_tool_call_and_its_result_reach_the_channel() {
        let model = MockCompletionModel::from_stream_turns(vec![
            vec![
                MockStreamEvent::tool_call(
                    "c1",
                    "spawn_agent",
                    json!({"prompt": "sub", "tools": []}),
                ),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("sub done"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("done"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ])
        .erase();
        let session = Session::new(
            Recorder {
                prompt: Some("go".into()),
                ..Default::default()
            },
            "preamble",
            model,
            10_000,
            None,
            [ToolName::SpawnAgent],
            0,
        )
        .expect("a session from a mock model");

        let channel = session.serve().await.expect("the turn settles");

        let [
            Outgoing::ToolCall { id, name, .. },
            Outgoing::ToolResult {
                id: result_id,
                output,
            },
            Outgoing::Text(text),
        ] = channel.events.as_slice()
        else {
            panic!(
                "the turn must stream a call, its result and the answer: {:?}",
                channel.events
            );
        };
        assert_eq!(name, "spawn_agent");
        assert_eq!(result_id, id, "the result answers its own call");
        assert!(output.contains("sub done"), "{output}");
        assert_eq!(text, "done");
    }
}
