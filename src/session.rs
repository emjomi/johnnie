mod compaction;
mod recorder;

use std::{env, io, path::PathBuf};

use anyhow::Result;
use futures::StreamExt;
use jiff::Zoned;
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
    tools::{SessionFacts, ToolName},
};
use compaction::{Compaction, Compactor, Summary};

const MAX_TURNS: usize = 1000;

/// The dir named by `name` under the sessions root — a root session's or a
/// job's dir; its whole delegation tree lives there, so a job's runs share
/// it by its slug.
pub fn session_path(name: &str) -> io::Result<PathBuf> {
    let state = match xdg_dir(env::var_os("XDG_STATE_HOME")) {
        Some(state) => state,
        None => home()?.join(".local/state"),
    };
    Ok(state.join("johnnie").join("sessions").join(name))
}

/// One conversation over a channel: a dedicated agent, message history, and
/// its dir — which holds its `transcript.jsonl` log and the `run_bash`
/// workspace (the sandbox's `/tmp`). A subagent's dir is its parent's, so a
/// whole delegation tree logs to its root's one file; nothing ever deletes
/// a dir.
pub struct Session<C: Channel> {
    id: Uuid,
    parent_id: Option<Uuid>,
    dir: PathBuf,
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
    pub fn root(self) -> Result<Session<C>> {
        let id = Uuid::now_v7();
        Ok(self.bake(id, None, 0, session_path(&id.to_string())?))
    }

    /// A job: every run of it shares the one dir and log named after its
    /// slug, which the config guarantees is a safe path component.
    pub fn named(self, name: &str) -> Result<Session<C>> {
        Ok(self.bake(Uuid::now_v7(), None, 0, session_path(name)?))
    }

    /// A subagent: fresh id, `parent_id` — the spawning session's,
    /// dir — the parent's (and so its root's), depth — `parent_depth + 1`.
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
        } = self;
        // the tool server is assembled by hand so the agent's own registry is
        // the single source of its tool definitions: the summary request keeps
        // the agent's prefix to stay a cheap prefill
        let facts = SessionFacts {
            id,
            dir: &dir,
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
            parent_id,
            dir,
            agent,
            channel,
            history: Vec::new(),
            compaction,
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
        // both the turn's archive and its settled history count from here
        let input_len = self.history.len();

        let mut stream = self.agent.prompt(text).history(&self.history).stream();
        // `failure` is what killed the turn (its stream or an undeliverable
        // send) and becomes the `turn_failed` line; `delivery` is that send
        // error, returned to `serve` only once the turn is archived
        let mut run = None;
        let mut failure = None;
        let mut delivery = None;
        while let Some(item) = stream.next().await {
            // the turn's last call may have summarized *and* errored: take
            // the notices on every item, whatever it turns out to be
            let notices = self.compaction.take_notices();
            let event = match item {
                Ok(MultiTurnStreamItem::FinalResponse(response)) => {
                    run = Some(response.messages);
                    None
                }
                // rig yields nothing after an error item; it ends the turn
                // only once that call's notices (if any) have gone out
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
                    // a stream error outranks this one as the turn's cause
                    failure.get_or_insert_with(|| err.to_string());
                    delivery = Some(err);
                    break;
                }
            }
            if failure.is_some() {
                break;
            }
        }

        // archived before the history settles, so the two always say the
        // same thing
        let in_force = self.compaction.take();
        let source = recorder::Source {
            timestamp: Zoned::now(),
            session: self.id,
            parent: self.parent_id,
        };
        let entries = recorder::batch(
            &source,
            run.as_deref(),
            in_force.as_ref().map_or(0, |c| c.cut_in_run(input_len)),
            in_force.as_ref().map(Summary::text),
            failure.as_deref(),
        );
        // a log that cannot be written must never cost the session its turn
        let transcript = self.transcript();
        if let Err(err) = recorder::record(&transcript, &entries).await {
            warn!("turn not archived to {} ({err:#})", transcript.display());
        }
        match (run, in_force) {
            (Some(run), Some(in_force)) => self.history = in_force.persisted(input_len, run),
            (Some(run), None) => self.history.extend(run),
            // a dead turn leaves rig reported nothing but its summary, so
            // that summary becomes the history the next turn starts from; its
            // tallied tokens belonged to the transcript the summary replaced
            (None, Some(in_force)) => {
                self.history = in_force.resumed();
                self.compaction.forget_tokens();
            }
            (None, None) => {}
        }

        delivery.map_or(Ok(()), Err)
    }

    fn transcript(&self) -> PathBuf {
        self.dir.join("transcript.jsonl")
    }
}

/// The streamed item as the channel sees it: a malformed call keeps its raw
/// text, and the channel shows that, not the part rig parsed.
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
    use crate::tools::ToolName;

    /// A channel that delivers its prompt once and records everything sent to it.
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

    /// The tool runs as `spawn_agent` over its own `Oneshot`: the subagent
    /// consumes the scripted turn between the call and the parent's answer.
    /// The session is `spawned_by` after a temp dir rather than `root()`ed:
    /// like any session it archives its transcript, and mock turns must not
    /// reach the real session archive.
    #[tokio::test]
    async fn a_tool_call_and_its_result_reach_the_channel() {
        // pid-suffixed: a parallel test run (or another user's) must not clash
        let dir = std::env::temp_dir().join(format!("johnnie-session-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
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
        )
        .spawned_by(Uuid::nil(), 0, dir.clone());

        let channel = session.serve().await.expect("the turn settles");
        let transcript = std::fs::read_to_string(dir.join("transcript.jsonl"))
            .expect("the turn archived its transcript to the session's dir");
        assert!(
            transcript.contains("\"type\":\"message\"")
                && transcript.contains("\"go\"")
                && transcript.contains("\"parent\"")
                && transcript.contains("sub done"),
            "the whole tree — the root's turn and its subagent's — logs to \
             the root's one file: {transcript}"
        );
        std::fs::remove_dir_all(&dir).expect("the test's transcript dir is removable");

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
