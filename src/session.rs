pub mod compactor;
pub mod recorder;

use std::{
    collections::HashSet,
    env, io,
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};

use anyhow::Result;
use futures::StreamExt;
use johnnie::{Outgoing, home, xdg_dir};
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
    tools::{EgressPolicy, SessionFacts, ToolName},
};
use compactor::Compactor;

const MAX_TURNS: usize = 1000;

pub const TRANSCRIPT: &str = "transcript.jsonl";

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn session_path(name: &str) -> io::Result<PathBuf> {
    let state = match xdg_dir(env::var_os("XDG_STATE_HOME")) {
        Some(state) => state,
        None => home()?.join(".local/state"),
    };
    Ok(state.join("johnnie").join("sessions").join(name))
}

pub struct Session<C: Channel> {
    id: Uuid,
    parent_id: Option<Uuid>,
    agent: Agent,
    channel: C,
    recorder: recorder::Recorder,
}

pub struct SessionBuilder<C: Channel> {
    channel: C,
    preamble: String,
    model: DynModel<Completion>,
    context_size: u64,
    tools: Vec<ToolName>,
    allowed_hosts: EgressPolicy,
}

impl<C: Channel> SessionBuilder<C> {
    pub fn root(self) -> Result<Session<C>> {
        let id = Uuid::now_v7();
        Ok(self.bake(id, None, 0, session_path(&id.to_string())?))
    }

    // the job slug, already validated as a safe path component by the config
    pub fn named(self, name: &str) -> Result<Session<C>> {
        Ok(self.bake(Uuid::now_v7(), None, 0, session_path(name)?))
    }

    pub fn spawned_by(self, parent_id: Uuid, parent_depth: usize, dir: PathBuf) -> Session<C> {
        self.bake(Uuid::now_v7(), Some(parent_id), parent_depth + 1, dir)
    }

    fn bake(self, id: Uuid, parent_id: Option<Uuid>, depth: usize, dir: PathBuf) -> Session<C> {
        let Self {
            channel,
            preamble,
            model,
            context_size,
            tools,
            allowed_hosts,
        } = self;
        // hand-assembled so the agent's own registry stays the single source of
        // its tool definitions, keeping the summary request a cheap prefill
        let facts = SessionFacts {
            id,
            dir: &dir,
            model: &model,
            context_size,
            depth,
            toolset: &tools,
            allowed_hosts: &allowed_hosts,
        };
        let tool_handle = tools
            .iter()
            .fold(ToolServer::new(), |server, &name| {
                name.register(server, &facts)
            })
            .run();
        let recorder = recorder::Recorder::new(dir.join(TRANSCRIPT), id, parent_id);
        let compactor = Compactor::new(
            model.clone(),
            context_size,
            &preamble,
            tool_handle.static_tool_defs(),
            recorder.clone(),
        );
        let agent = AgentBuilder::new(model)
            .preamble(&preamble)
            .tool_server_handle(tool_handle)
            .default_max_turns(MAX_TURNS)
            // rig fires hooks in this order, and the `Recorder`'s archive of a call
            // expects that call's summary already reported by the `Compactor`
            .add_hook(compactor)
            .add_hook(recorder.clone())
            .build();

        Session {
            id,
            parent_id,
            agent,
            channel,
            recorder,
        }
    }
}

impl<C: Channel> Session<C> {
    pub fn builder(
        channel: C,
        preamble: &str,
        model: DynModel<Completion>,
        context_size: u64,
        tools: impl IntoIterator<Item = ToolName>,
        allowed_hosts: EgressPolicy,
    ) -> SessionBuilder<C> {
        let mut seen = HashSet::new();
        let tools = tools
            .into_iter()
            .filter(|tool| seen.insert(*tool))
            .collect();
        SessionBuilder {
            channel,
            preamble: preamble.to_string(),
            model,
            context_size,
            tools,
            allowed_hosts,
        }
    }

    #[tracing::instrument(name = "session", skip_all, fields(id = %self.id, parent_id = ?self.parent_id))]
    pub async fn serve(mut self) -> Result<C> {
        loop {
            let Some(text) = self.channel.recv().await? else {
                return Ok(self.channel);
            };

            self.turn(&text).await?;

            if let Err(err) = self.channel.end_turn().await {
                warn!("end_turn failed ({err:#})");
            }
        }
    }

    async fn turn(&mut self, text: &str) -> Result<()> {
        let mut stream = self
            .agent
            .prompt(text)
            .history(self.recorder.live())
            .stream();
        let mut failure = None;
        let mut delivery = None;
        while let Some(item) = stream.next().await {
            // the last call may have summarized *and* errored, so notices
            // ride every item
            let notices = self.recorder.take_notices();
            let event = match item {
                Ok(MultiTurnStreamItem::FinalResponse(_)) => None,
                Err(err) => {
                    warn!("turn failed ({err:#})");
                    failure = Some(err.to_string());
                    None
                }
                Ok(item) => outgoing(item),
            };
            for event in event
                .into_iter()
                .chain(notices.into_iter().map(Outgoing::Compacting))
            {
                if let Err(err) = self.channel.send(event).await {
                    warn!("turn could not be delivered ({err:#})");
                    failure.get_or_insert_with(|| err.to_string());
                    delivery = Some(err);
                    break;
                }
            }
            if failure.is_some() {
                break;
            }
        }

        if let Some(error) = &failure {
            self.recorder.fail(error).await;
        }

        delivery.map_or(Ok(()), Err)
    }
}

fn outgoing(item: MultiTurnStreamItem) -> Option<Outgoing> {
    match item {
        MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Text {
            text, ..
        })) => Some(Outgoing::Text(text)),
        MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Reasoning {
            text,
            ..
        })) => Some(Outgoing::Reasoning(text)),
        MultiTurnStreamItem::ToolCall { tool_call } => Some(Outgoing::ToolCall {
            id: tool_call.id.to_string(),
            name: tool_call.function.name.to_string(),
            args: tool_call
                .function
                .invalid_arguments
                .clone()
                .unwrap_or_else(|| tool_call.function.arguments_value().to_string()),
        }),
        MultiTurnStreamItem::ToolResult { tool_result } => Some(Outgoing::ToolResult {
            id: tool_result.call.to_string(),
            output: tool_result
                .content
                .iter()
                .map(|item| match item {
                    ToolResultContent::Text(text) => text.text.clone(),
                    ToolResultContent::Json { value } => value.to_string(),
                    _ => String::new(),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use rig::test_utils::{MockCompletionModel, MockStreamEvent};
    use serde_json::json;

    use super::*;
    use crate::test_utils::TestDir;
    use crate::tools::ToolName;

    #[derive(Default)]
    struct Probe {
        prompt: Option<String>,
        events: Vec<Outgoing>,
    }

    impl Channel for Probe {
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

    #[tokio::test]
    async fn a_tool_call_and_its_result_reach_the_channel() {
        let dir = TestDir::new("tree");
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
            Probe {
                prompt: Some("go".into()),
                ..Default::default()
            },
            "preamble",
            model,
            10_000,
            [ToolName::SpawnAgent],
            EgressPolicy::default(),
        )
        .spawned_by(Uuid::nil(), 0, dir.path().to_path_buf());

        let channel = session.serve().await.expect("the turn settles");
        let transcript = std::fs::read_to_string(dir.transcript())
            .expect("the turn archived its transcript to the session's dir");
        assert!(
            transcript.contains("\"type\":\"message\"")
                && transcript.contains("\"go\"")
                && transcript.contains("\"parent_id\"")
                && transcript.contains("sub done"),
            "the whole tree — the root's turn and its subagent's — logs to \
             the root's one file: {transcript}"
        );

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

    #[test]
    fn duplicate_tools_are_deduplicated_in_order() {
        let model =
            MockCompletionModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new()).erase();
        let builder = Session::builder(
            Probe::default(),
            "preamble",
            model,
            10_000,
            [ToolName::WebSearch, ToolName::ReadFile, ToolName::WebSearch],
            EgressPolicy::default(),
        );
        assert_eq!(builder.tools, vec![ToolName::WebSearch, ToolName::ReadFile]);
    }

    #[tokio::test]
    async fn a_dead_turn_archives_its_prompt_then_its_failure() {
        let dir = TestDir::new("dead-turn");
        let model =
            MockCompletionModel::from_stream_turns(vec![vec![MockStreamEvent::error("boom")]])
                .erase();
        let session = Session::builder(
            Probe {
                prompt: Some("go".into()),
                ..Default::default()
            },
            "preamble",
            model,
            10_000,
            [],
            EgressPolicy::default(),
        )
        .spawned_by(Uuid::nil(), 0, dir.path().to_path_buf());

        session
            .serve()
            .await
            .expect("a dead turn settles the session");
        let lines: Vec<String> = std::fs::read_to_string(dir.transcript())
            .expect("the dead turn archived to the session's dir")
            .lines()
            .map(str::to_string)
            .collect();
        let [prompt, failure] = lines.as_slice() else {
            panic!("a dead turn archives its prompt, then notes its death: {lines:?}");
        };
        assert!(
            prompt.contains("\"role\":\"user\"") && prompt.contains("go"),
            "{prompt}"
        );
        assert!(
            failure.contains("\"type\":\"turn_failed\"") && failure.contains("boom"),
            "{failure}"
        );
    }
}
