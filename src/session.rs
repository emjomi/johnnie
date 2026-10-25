use std::{io, path::PathBuf};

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
/// Its `id` and `parent_id` (the session that spawned it) — its place in the
/// delegation tree — are for the logs alone.
pub struct Session<C: Channel> {
    id: Uuid,
    parent_id: Option<Uuid>,
    agent: Agent,
    channel: C,
    history: Vec<Message>,
    compaction: Compaction,
}

/// The only way to a `Session`: each of its three origin methods consumes the
/// builder and yields the finished `Session` — a session can never carry two
/// origins, or none.
pub struct SessionBuilder<C: Channel> {
    channel: C,
    preamble: String,
    model: DynModel<Completion>,
    context_size: u64,
    tools: Vec<ToolName>,
}

impl<C: Channel> SessionBuilder<C> {
    /// A root session: fresh id, no parent, workspace derived from the id,
    /// depth 0.
    pub fn root(self) -> Result<Session<C>> {
        self.bake(None, 0, |id| workspace_path(&id.simple().to_string()))
    }

    /// A job: fresh id with no parent, workspace dir named after its slug,
    /// depth 0. The name doubles as a path component under the sessions
    /// root, so the config refuses anything that is not a slug.
    pub fn named(self, name: &str) -> Result<Session<C>> {
        self.bake(None, 0, |_| workspace_path(name))
    }

    /// A subagent: fresh id, `parent_id` — the spawning session's,
    /// workspace — the parent's, depth — `parent_depth + 1`.
    pub fn spawned_by(
        self,
        parent_id: Uuid,
        parent_depth: usize,
        workspace: PathBuf,
    ) -> Result<Session<C>> {
        self.bake(Some(parent_id), parent_depth + 1, |_| Ok(workspace))
    }

    /// The origin methods' shared tail: only here an id is minted — fresh
    /// for every session, and its workspace comes from `workspace`.
    fn bake(
        self,
        parent_id: Option<Uuid>,
        depth: usize,
        workspace: impl FnOnce(Uuid) -> io::Result<PathBuf>,
    ) -> Result<Session<C>> {
        let Self {
            channel,
            preamble,
            model,
            context_size,
            tools,
        } = self;
        let id = Uuid::new_v4();
        let workspace = workspace(id)?;
        // the tool server is assembled by hand so the agent's own registry is
        // the single source of its tool definitions: the summary request keeps
        // the agent's prefix to stay a cheap prefill
        let facts = SessionFacts {
            id,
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
            &preamble,
            tool_handle.static_tool_defs(),
        );
        let compaction = compactor.handle();
        let agent = AgentBuilder::new(model)
            .preamble(&preamble)
            .tool_server_handle(tool_handle)
            .default_max_turns(MAX_TURNS)
            .add_hook(compactor)
            .build();

        Ok(Session {
            id,
            parent_id,
            agent,
            channel,
            history: Vec::new(),
            compaction,
        })
    }
}

impl<C: Channel> Session<C> {
    /// Starts a `Session`.
    pub fn builder(
        channel: C,
        preamble: &str,
        model: DynModel<Completion>,
        context_size: u64,
        tools: impl IntoIterator<Item = ToolName>,
    ) -> SessionBuilder<C> {
        SessionBuilder {
            channel,
            preamble: preamble.to_string(),
            model,
            context_size,
            tools: tools.into_iter().collect(),
        }
    }

    /// Serves the channel until it hangs up, then hands it back.
    #[tracing::instrument(name = "session", skip_all, fields(id = %self.id, parent_id = ?self.parent_id))]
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
        let session = Session::builder(
            Recorder {
                prompt: Some("go".into()),
                ..Default::default()
            },
            "preamble",
            model,
            10_000,
            [ToolName::SpawnAgent],
        )
        .root()
        .expect("a root session from a mock model");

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
