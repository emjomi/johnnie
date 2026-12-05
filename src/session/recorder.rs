use std::{
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use jiff::Zoned;
use rig::{
    agent::{
        AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, ModelTurnAction,
        ModelTurnFinished, RunSettled, SettledOutcome,
    },
    completion::Usage,
    message::Message,
};
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tracing::warn;
use uuid::Uuid;

#[derive(Serialize)]
struct Source {
    timestamp: Zoned,
    id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<Uuid>,
}

impl Source {
    fn now(id: Uuid, parent_id: Option<Uuid>) -> Self {
        Self {
            timestamp: Zoned::now(),
            id,
            parent_id,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Entry<'a> {
    Message {
        #[serde(flatten)]
        source: &'a Source,
        call: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        message: &'a Message,
    },
    Compaction {
        #[serde(flatten)]
        source: &'a Source,
        summary: &'a str,
        tokens_before: u64,
        usage: Usage,
    },
    TurnFailed {
        #[serde(flatten)]
        source: &'a Source,
        error: &'a str,
    },
}

// `text` replaces a transcript's first `covered` messages; the prompt a
// summary was made from counts too
#[derive(Clone)]
pub struct Summary {
    pub text: String,
    pub covered: usize,
}

struct Compaction {
    summary: Summary,
    tokens_before: u64,
    usage: Usage,
}

impl Summary {
    pub fn history(&self, transcript: &[Message]) -> Vec<Message> {
        std::iter::once(summary_message(&self.text))
            .chain(
                transcript[self.covered.min(transcript.len())..]
                    .iter()
                    .cloned(),
            )
            .collect()
    }
}

fn summary_message(summary: &str) -> Message {
    Message::user(format!(
        "The previous conversation was compacted. Use this summary as context:\n\n{summary}"
    ))
}

// providers reject a history ending on an unanswered call, so a dead turn's
// trailing tool call stays out of the live history
fn live_tail(live: &mut Vec<Message>) {
    if let Some(Message::Assistant(turn)) = live.last()
        && turn.tool_calls().next().is_some()
    {
        live.pop();
    }
}

#[derive(Default)]
struct Run {
    base: usize,
    written: usize,
    // the active model-call index (used for prompts and uncounted messages)
    call: usize,
    tally: VecDeque<(usize, Usage)>,
    // a fresh summary, waiting to be logged by its own call
    pending: Option<Compaction>,
    // the run's last summary, cut into the live history as the run settles
    latest: Option<Summary>,
}

#[derive(Default)]
struct Shared {
    live: Vec<Message>,
    notices: Vec<String>,
    run: Run,
}

impl Run {
    // stamp each line with the model call that made it: an assistant line pops
    // its own call's counters off the tally, while other lines inherit the last
    // assistant stamp (or the batch's own call if they lead the batch)
    fn claim<'a>(
        &mut self,
        source: &'a Source,
        messages: impl IntoIterator<Item = &'a Message>,
    ) -> Vec<Entry<'a>> {
        let mut stamp = self.call;
        messages
            .into_iter()
            .map(|message| {
                let usage = match message {
                    Message::Assistant(..) => self.tally.pop_front().map(|(made, usage)| {
                        stamp = made;
                        usage
                    }),
                    _ => None,
                };
                Entry::Message {
                    source,
                    call: stamp,
                    usage,
                    message,
                }
            })
            .collect()
    }
}

// the session log and the live history in one agent hook: `on_completion_call`
// archives what each call newly sees (a fresh summary as a `compaction` line
// on its very cut), `on_run_settled` the committed remainder — the log always
// holds exactly what the live request saw; crash and resume rules: AGENTS.md
#[derive(Clone)]
pub struct Recorder {
    log: PathBuf,
    id: Uuid,
    parent_id: Option<Uuid>,
    shared: Arc<Mutex<Shared>>,
}

impl Recorder {
    pub fn new(log: PathBuf, id: Uuid, parent_id: Option<Uuid>) -> Self {
        Self {
            log,
            id,
            parent_id,
            shared: Arc::new(Mutex::new(Shared::default())),
        }
    }

    pub fn live(&self) -> Vec<Message> {
        self.shared
            .lock()
            .expect("recorder state lock is never poisoned")
            .live
            .clone()
    }

    pub fn take_notices(&self) -> Vec<String> {
        std::mem::take(
            &mut self
                .shared
                .lock()
                .expect("recorder state lock is never poisoned")
                .notices,
        )
    }

    pub fn note_compaction(&self, summary: Summary, tokens_before: u64, usage: Usage) {
        let mut shared = self
            .shared
            .lock()
            .expect("recorder state lock is never poisoned");
        shared.notices.push(summary.text.clone());
        shared.run.latest = Some(summary.clone());
        shared.run.pending = Some(Compaction {
            summary,
            tokens_before,
            usage,
        });
    }

    pub async fn fail(&self, error: &str) {
        let source = Source::now(self.id, self.parent_id);
        self.write(&[Entry::TurnFailed {
            source: &source,
            error,
        }])
        .await;
    }

    async fn write(&self, entries: &[Entry<'_>]) {
        if let Err(err) = record(&self.log, entries).await {
            warn!("entries not archived to {} ({err:#})", self.log.display());
        }
    }
}

impl AgentHook for Recorder {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        let source = Source::now(self.id, self.parent_id);
        let (mut entries, cut) = {
            let shared = &mut *self
                .shared
                .lock()
                .expect("recorder state lock is never poisoned");
            let run = &mut shared.run;
            if event.turn == 1 {
                run.base = event.history.len();
                run.written = 0;
                run.tally.clear();
            }
            run.call = event.turn;
            // what this call is about to see, minus what its calls already archived
            let batch: Vec<&Message> = event.history[run.base..]
                .iter()
                .chain([event.prompt])
                .skip(run.written)
                .collect();
            let cut = run.pending.take().map(|compaction| {
                let split = cut_in(&compaction.summary, run.base, run.written, batch.len());
                (compaction, split)
            });
            run.written += batch.len();
            shared.live.extend(batch.iter().copied().cloned());
            let entries = run.claim(&source, batch);
            (entries, cut)
        };
        if let Some((compaction, split)) = &cut {
            entries.insert(
                *split,
                Entry::Compaction {
                    source: &source,
                    summary: &compaction.summary.text,
                    tokens_before: compaction.tokens_before,
                    usage: compaction.usage,
                },
            );
        }
        self.write(&entries).await;
        CompletionCallAction::continue_run()
    }

    async fn on_model_turn_finished(
        &self,
        _ctx: &HookContext,
        event: ModelTurnFinished<'_>,
    ) -> ModelTurnAction {
        self.shared
            .lock()
            .expect("recorder state lock is never poisoned")
            .run
            .tally
            .push_back((event.turn, event.usage));
        ModelTurnAction::continue_run()
    }

    // the remainder is what no later call ever saw, hence was never archived
    async fn on_run_settled(&self, _ctx: &HookContext, event: RunSettled<'_>) {
        let source = Source::now(self.id, self.parent_id);
        let entries = {
            let shared = &mut *self
                .shared
                .lock()
                .expect("recorder state lock is never poisoned");
            let run = &mut shared.run;
            let committed = event.messages.unwrap_or_default();
            let remainder = &committed[run.written.min(committed.len())..];
            shared.live.extend(remainder.iter().cloned());
            let entries = run.claim(&source, remainder);
            run.tally.clear();
            if matches!(event.outcome, SettledOutcome::Error(_)) {
                live_tail(&mut shared.live);
            }
            if let Some(summary) = run.latest.take() {
                shared.live = summary.history(&shared.live);
            }
            entries
        };
        self.write(&entries).await;
    }
}

// a summary's cut within a batch starting at `written` messages into a run
// whose history began with `base` messages
fn cut_in(summary: &Summary, base: usize, written: usize, batch: usize) -> usize {
    summary.covered.saturating_sub(base + written).min(batch)
}

// every session log shares this one lock, so no two batches interleave in a file
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn render(entries: &[Entry<'_>]) -> String {
    let mut text = String::new();
    for entry in entries {
        let line = serde_json::to_string(entry).expect("an entry always serializes");
        text.push_str(&line);
        text.push('\n');
    }
    text
}

async fn record(log: &Path, entries: &[Entry<'_>]) -> io::Result<()> {
    let lines = render(entries);
    if lines.is_empty() {
        return Ok(());
    }
    let _guard = LOCK.lock().await;
    let dir = log
        .parent()
        .expect("a transcript path always names a file in a dir");
    tokio::fs::create_dir_all(dir).await?;
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .await?;
    file.write_all(lines.as_bytes()).await?;
    // a tokio write resolves once the bytes are only queued for the blocking
    // pool — this flush is what makes `record` really have archived them
    file.flush().await
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use rig::{
        agent::MultiTurnStreamItem,
        message::{AssistantContent, AssistantMessage, CallId, ToolCall, ToolFunction, ToolName},
        test_utils::MockStreamEvent,
    };
    use serde_json::json;

    use super::*;
    use crate::test_utils::{TestAgent, TestDir};

    fn read(log: &Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .expect("the session archived its transcript")
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn source(parent: Option<Uuid>) -> Source {
        Source::now(Uuid::from_u128(1), parent)
    }

    fn lines(entries: &[Entry<'_>]) -> Vec<String> {
        render(entries).lines().map(str::to_string).collect()
    }

    fn message<'a>(source: &'a Source, message: &'a Message) -> Entry<'a> {
        Entry::Message {
            source,
            call: 1,
            usage: None,
            message,
        }
    }

    #[tokio::test]
    async fn a_record_appends_under_a_created_dir() {
        let dir = TestDir::new("record");
        let log = dir.transcript();
        let source = source(None);
        let one = Message::user("one");
        record(
            &log,
            &[
                message(&source, &one),
                Entry::TurnFailed {
                    source: &source,
                    error: "boom",
                },
            ],
        )
        .await
        .unwrap();
        record(&log, &[]).await.unwrap(); // an empty batch must not touch the file
        let content = read(&log);
        assert_eq!(content.len(), 2, "both writes appended in order");
        assert!(content[0].contains("one"), "{}", content[0]);
        assert!(content[1].contains("boom"), "{}", content[1]);
    }

    #[test]
    fn entries_are_self_containing_single_lines() {
        let source = source(Some(Uuid::from_u128(2)));
        let prompt = Message::user("prompt");
        let entries = vec![
            message(&source, &prompt),
            Entry::Compaction {
                source: &source,
                summary: "the summary",
                tokens_before: 9_500,
                usage: Usage::default(),
            },
            Entry::TurnFailed {
                source: &source,
                error: "boom",
            },
        ];
        for line in lines(&entries) {
            assert!(
                !line.contains('\n'),
                "an entry must occupy one line: {line}"
            );
            assert!(
                line.contains(&format!("\"id\":\"{}\"", source.id)),
                "{line}"
            );
            assert!(
                line.contains(&format!("\"parent_id\":\"{}\"", source.parent_id.unwrap())),
                "{line}"
            );
        }
    }

    #[test]
    fn a_root_line_carries_no_parent() {
        let source = source(None);
        let prompt = Message::user("prompt");
        assert!(!lines(&[message(&source, &prompt)])[0].contains("parent"));
    }

    #[tokio::test]
    async fn a_turn_archives_its_prompt_before_it_answers() {
        // an (infinite) threshold keeps the compactor silent — these turns
        // archive exactly what the bare recorder sees
        let harness = TestAgent::new(
            "prompt-first",
            u64::MAX,
            vec![vec![
                MockStreamEvent::text("the answer"),
                MockStreamEvent::final_response_with_default_usage(),
            ]],
            [],
        );
        let mut stream = harness.agent.prompt("start now").stream();
        // one poll is the call's first streamed event — the prompt is archived
        // while the turn is still streaming, the answer is not yet committed
        stream
            .next()
            .await
            .expect("an item")
            .expect("a clean stream");
        let mid = read(&harness.dir.transcript());
        assert!(
            mid.iter().any(|line| line.contains("start now")),
            "the prompt must be archived mid-stream: {mid:?}"
        );
        assert!(
            !mid.iter().any(|line| line.contains("the answer")),
            "nothing settled may precede the settled turn: {mid:?}"
        );
        while let Some(item) = stream.next().await {
            assert!(item.is_ok(), "the run failed: {item:?}");
        }
        let end = read(&harness.dir.transcript());
        assert!(
            end.iter().any(|line| line.contains("the answer")),
            "the settled answer must be archived: {end:?}"
        );
    }

    #[tokio::test]
    async fn a_turn_archives_every_message_it_commits_once() {
        let harness = TestAgent::new(
            "every-message",
            u64::MAX,
            vec![
                vec![
                    MockStreamEvent::tool_call("c1", "add", json!({"x": 1, "y": 2})),
                    MockStreamEvent::final_response_with_default_usage(),
                ],
                vec![
                    MockStreamEvent::text("the answer"),
                    MockStreamEvent::final_response_with_default_usage(),
                ],
            ],
            [],
        );
        let mut stream = harness.agent.prompt("start now").stream();
        while let Some(item) = stream.next().await {
            assert!(item.is_ok(), "the run failed: {item:?}");
        }
        let content = read(&harness.dir.transcript());
        let [prompt, call, result, answer] = content.as_slice() else {
            panic!("the turn must archive prompt, call, result and answer: {content:?}");
        };
        assert!(
            prompt.contains("\"role\":\"user\"") && prompt.contains("start now"),
            "{prompt}"
        );
        assert!(call.contains("c1"), "{call}");
        assert!(result.contains("\"role\":\"user\""), "{result}");
        assert!(answer.contains("the answer"), "{answer}");
    }

    #[tokio::test]
    async fn the_assistant_line_carries_the_usage_the_endpoint_counted() {
        let harness = TestAgent::new(
            "usage-lines",
            u64::MAX,
            vec![
                vec![
                    MockStreamEvent::tool_call("c1", "add", json!({"x": 1, "y": 2})),
                    MockStreamEvent::final_response_with_total_tokens(31_000),
                ],
                vec![
                    MockStreamEvent::text("the answer"),
                    MockStreamEvent::final_response_with_total_tokens(32_000),
                ],
            ],
            [],
        );
        harness.drive("start now", vec![]).await;
        let entries: Vec<serde_json::Value> = read(&harness.dir.transcript())
            .iter()
            .map(|line| serde_json::from_str(line).expect("an archived line parses"))
            .collect();
        let [prompt, call, result, answer] = entries.as_slice() else {
            panic!("the turn must archive prompt, call, result and answer: {entries:?}")
        };
        assert_eq!(prompt["call"], 1);
        assert!(prompt.get("usage").is_none(), "{prompt}");
        assert_eq!(call["call"], 1);
        assert_eq!(call["usage"]["total_tokens"], 31_000);
        assert_eq!(result["call"], 1);
        assert!(result.get("usage").is_none(), "{result}");
        assert_eq!(answer["call"], 2);
        assert_eq!(answer["usage"]["total_tokens"], 32_000);
    }

    #[tokio::test]
    async fn every_turn_of_a_session_starts_its_own_tally() {
        let harness = TestAgent::new(
            "tally-per-turn",
            u64::MAX,
            vec![
                vec![
                    MockStreamEvent::text("the answer"),
                    MockStreamEvent::final_response_with_total_tokens(12_000),
                ],
                vec![
                    MockStreamEvent::text("the answer again"),
                    MockStreamEvent::final_response_with_total_tokens(13_000),
                ],
            ],
            [],
        );
        harness.drive("first", vec![]).await;
        harness.drive("second", harness.recorder.live()).await;
        let lines = read(&harness.dir.transcript());
        let tallies: Vec<&String> = lines
            .iter()
            .filter(|line| line.contains("total_tokens"))
            .collect();
        assert_eq!(tallies.len(), 2, "one counted line per turn: {lines:?}");
        assert!(
            tallies[0].contains("\"total_tokens\":12000"),
            "{}",
            tallies[0]
        );
        assert!(
            tallies[1].contains("\"total_tokens\":13000"),
            "{}",
            tallies[1]
        );
    }

    #[tokio::test]
    async fn a_dropped_run_leaves_no_tally_for_the_next_turn() {
        let harness = TestAgent::new(
            "dropped-tally",
            u64::MAX,
            vec![
                vec![
                    MockStreamEvent::tool_call("c1", "add", json!({"x": 1, "y": 2})),
                    MockStreamEvent::final_response_with_total_tokens(11_000),
                ],
                vec![
                    MockStreamEvent::text("the answer"),
                    MockStreamEvent::final_response_with_total_tokens(13_000),
                ],
            ],
            [],
        );
        let mut stream = harness.agent.prompt("go").stream();
        let mut saw_call = false;
        while let Some(item) = stream.next().await {
            if saw_call {
                break;
            }
            saw_call = matches!(item, Ok(MultiTurnStreamItem::CompletionCall(..)));
        }
        drop(stream);
        harness.drive("second", harness.recorder.live()).await;
        let lines = read(&harness.dir.transcript());
        assert!(
            lines.iter().all(|line| !line.contains("11000")),
            "the dropped run's counters stay unclaimed: {lines:?}"
        );
        assert!(
            lines
                .last()
                .is_some_and(|line| line.contains("\"total_tokens\":13000")),
            "the settled turn carries its own counters: {lines:?}"
        );
    }

    #[tokio::test]
    async fn the_history_a_turn_starts_from_is_not_rearchived() {
        let harness = TestAgent::new(
            "no-rearchive",
            u64::MAX,
            vec![vec![
                MockStreamEvent::text("the answer"),
                MockStreamEvent::final_response_with_default_usage(),
            ]],
            [],
        );
        let mut stream = harness
            .agent
            .prompt("start now")
            .history(vec![
                Message::user("old question"),
                Message::assistant("old answer"),
            ])
            .stream();
        while let Some(item) = stream.next().await {
            assert!(item.is_ok(), "the run failed: {item:?}");
        }
        let content = read(&harness.dir.transcript());
        assert_eq!(
            content.len(),
            2,
            "the turn archives its own two: {content:?}"
        );
        assert!(
            !content.iter().any(|line| line.contains("old question")),
            "the history the turn started from must stay out: {content:?}"
        );
    }

    #[tokio::test]
    async fn a_dead_run_leaves_its_committed_messages_to_the_log_and_history() {
        let harness = TestAgent::new(
            "dead-run",
            u64::MAX,
            vec![
                vec![
                    MockStreamEvent::tool_call("c1", "add", json!({"x": 1, "y": 2})),
                    MockStreamEvent::final_response_with_default_usage(),
                ],
                vec![MockStreamEvent::error("boom")],
            ],
            [],
        );
        let mut stream = harness.agent.prompt("start now").stream();
        while let Some(item) = stream.next().await {
            if item.is_err() {
                continue; // the failed turn ends the run
            }
        }
        let content = read(&harness.dir.transcript());
        let [prompt, call, result] = content.as_slice() else {
            panic!("the committed messages must be archived: {content:?}");
        };
        assert!(prompt.contains("start now"), "{prompt}");
        assert!(call.contains("c1"), "{call}");
        assert!(result.contains("\"role\":\"user\""), "{result}");
        assert_eq!(
            harness.recorder.live().len(),
            3,
            "a dead turn's committed messages live on in the history"
        );
    }

    #[test]
    fn a_summary_cuts_a_transcript_on_its_covered_prefix() {
        let whole = vec![Message::user("q"), Message::assistant("a")];
        let summary = Summary {
            text: "the summary".to_string(),
            covered: 2,
        };
        assert_eq!(
            summary.history(&whole),
            [summary_message("the summary")],
            "a summary over the whole transcript leaves only itself"
        );
        let summary = Summary {
            text: "the summary".to_string(),
            covered: 3,
        };
        assert_eq!(
            summary.history(&whole),
            [summary_message("the summary")],
            "a cut past the end clamps to the whole transcript"
        );
        let live = vec![
            Message::user("q"),
            Message::assistant("a call"),
            Message::tool_result(CallId::from_wire("c1"), ToolName::new("add").unwrap(), "3"),
        ];
        let summary = Summary {
            text: "the summary".to_string(),
            covered: 1,
        };
        assert_eq!(
            summary.history(&live),
            [
                summary_message("the summary"),
                live[1].clone(),
                live[2].clone()
            ],
            "the call whose result answers later stays after its cut"
        );
    }

    #[test]
    fn a_dead_turns_dangling_tool_call_is_display_only() {
        let dangling = Message::Assistant(AssistantMessage::new(vec![AssistantContent::ToolCall(
            ToolCall {
                id: CallId::from_wire("c1"),
                function: ToolFunction {
                    name: ToolName::new("add").unwrap(),
                    arguments: json!({"x": 1, "y": 2}).as_object().unwrap().clone(),
                    invalid_arguments: None,
                },
                native: None,
            },
        )]));
        let result =
            Message::tool_result(CallId::from_wire("c1"), ToolName::new("add").unwrap(), "3");

        let mut live = vec![Message::user("prompt"), dangling.clone()];
        live_tail(&mut live);
        assert_eq!(
            live,
            vec![Message::user("prompt")],
            "a call that will never be answered stays out of the live history"
        );

        let mut live = vec![Message::user("prompt"), dangling, result];
        live_tail(&mut live);
        assert_eq!(live.len(), 3, "an answered turn is carried whole");
    }
}
