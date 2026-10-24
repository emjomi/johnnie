use std::path::PathBuf;

use anyhow::{Result, ensure};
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
/// Its `id` — its place in the delegation tree — is for the logs alone.
pub struct Session<C: Channel> {
    id: String,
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
    /// A root session: id — a fresh uuid tag, workspace — derived from it,
    /// depth 0.
    pub fn root(self) -> Result<Session<C>> {
        let id = Uuid::new_v4().simple().to_string();
        let workspace = workspace_path(&id)?;
        Ok(self.bake(id, workspace, 0))
    }

    /// A job: id and workspace dir are its name, depth 0. The name doubles as
    /// a path component under the sessions root, so anything that is not a
    /// slug — and would escape or collapse onto that root — is refused here
    /// too, whatever the caller validated earlier.
    pub fn named(self, name: impl Into<String>) -> Result<Session<C>> {
        let id = name.into();
        ensure!(
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_')),
            "session name '{}' must be a slug: lowercase letters, digits, '-' or '_'",
            id
        );
        let workspace = workspace_path(&id)?;
        Ok(self.bake(id, workspace, 0))
    }

    /// A subagent: id — `parent_id.index`, workspace — the parent's,
    /// depth — `parent_depth + 1`; the workspace is given, not derived, so
    /// unlike the other origins this cannot fail.
    pub fn spawned_by(
        self,
        parent_id: &str,
        index: usize,
        parent_depth: usize,
        workspace: impl Into<PathBuf>,
    ) -> Session<C> {
        self.bake(
            format!("{parent_id}.{index}"),
            workspace.into(),
            parent_depth + 1,
        )
    }

    /// The origin methods' shared tail: a `Session` is assembled from a given
    /// identity only.
    fn bake(self, id: String, workspace: PathBuf, depth: usize) -> Session<C> {
        let Self {
            channel,
            preamble,
            model,
            context_size,
            tools,
        } = self;
        // the tool server is assembled by hand so the agent's own registry is
        // the single source of its tool definitions: the summary request keeps
        // the agent's prefix to stay a cheap prefill
        let facts = SessionFacts {
            id: &id,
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

        Session {
            id,
            agent,
            channel,
            history: Vec::new(),
            compaction,
        }
    }
}

impl<C: Channel> Session<C> {
    /// Starts a `Session`.
    pub fn builder(
        channel: C,
        preamble: impl Into<String>,
        model: DynModel<Completion>,
        context_size: u64,
        tools: impl IntoIterator<Item = ToolName>,
    ) -> SessionBuilder<C> {
        SessionBuilder {
            channel,
            preamble: preamble.into(),
            model,
            context_size,
            tools: tools.into_iter().collect(),
        }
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

    #[test]
    fn named_refuses_a_name_that_is_not_a_slug() {
        let model =
            MockCompletionModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new()).erase();
        for name in ["", "My Job", "a/b", ".."] {
            assert!(
                Session::builder(Recorder::default(), "", model.clone(), 1, [])
                    .named(name)
                    .is_err(),
                "`{name}` would escape or collapse onto the sessions root"
            );
        }
        assert!(
            Session::builder(Recorder::default(), "", model, 1, [])
                .named("a-b_1")
                .is_ok(),
            "a slug must name a session"
        );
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
