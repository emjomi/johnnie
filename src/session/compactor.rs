use std::sync::Mutex;

use crate::session::recorder::{Recorder, Summary};
use rig::{
    DynModel,
    agent::{
        AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, ModelTurnAction,
        ModelTurnFinished, RequestPatch, RunSettled, SettledOutcome,
    },
    completion::{CompletionRequest, ToolDefinition},
    message::{Message, UserContent},
    operation::Completion,
};
use tracing::{info, warn};

// the margin below the context leaves room for the summary request itself
const COMPACTION_THRESHOLD: f64 = 0.9;

const SUMMARY_INSTRUCTION: &str = "Summarize the conversation above so it can safely replace it for the next agent. \
Cover the goal, what is done, blockers, decisions, constraints, important context, next steps, and failed attempts. \
The next agent should be able to continue without asking the user again. \
Answer with the summary text alone.";

fn carries_tool_result(message: &Message) -> bool {
    matches!(
        message,
        Message::User { content }
            if content.iter().any(|item| matches!(item, UserContent::ToolResult(..)))
    )
}

// the leading transcript messages a summary may replace without orphaning a
// tool result from its call; a prompt answering a call keeps that call and all
// after it, a prompt of the turn's own is covered too
fn cut_point(history: &[Message], prompt: &Message) -> Option<usize> {
    if !carries_tool_result(prompt) {
        return (!history.is_empty()).then_some(history.len() + 1);
    }
    (1..history.len())
        .rev()
        .find(|index| !carries_tool_result(&history[*index]))
}

#[derive(Default)]
struct Policy {
    tokens: Option<u64>,
    in_force: Option<Summary>,
}

// the compaction policy as an agent hook: past the threshold the same model
// summarizes what it has seen, the summary is patched into every later call,
// and reported to the session's `Recorder` to log on the very cut it replaces
pub struct Compactor {
    model: DynModel<Completion>,
    threshold_tokens: u64,
    preamble: String,
    tools: Vec<ToolDefinition>,
    recorder: Recorder,
    state: Mutex<Policy>,
}

impl Compactor {
    // `preamble` and `tools` must be the agent's own, in its order — the summary
    // request continues the provider's own conversation, so caching prefills it
    pub fn new(
        model: DynModel<Completion>,
        context_size: u64,
        preamble: &str,
        tools: Vec<ToolDefinition>,
        recorder: Recorder,
    ) -> Self {
        Self {
            model,
            threshold_tokens: (context_size as f64 * COMPACTION_THRESHOLD) as u64,
            preamble: preamble.to_string(),
            tools,
            recorder,
            state: Mutex::new(Policy::default()),
        }
    }

    async fn summarize(
        &self,
        context: &[Message],
        event: &CompletionCallEvent<'_>,
        tokens_before: u64,
    ) -> Option<Summary> {
        let Some(covered) = cut_point(event.history, event.prompt) else {
            warn!("compaction skipped, the transcript has no safe prefix to replace");
            return None;
        };

        let response = match self
            .model
            .call(
                CompletionRequest::new(Message::user(SUMMARY_INSTRUCTION))
                    .preamble(&self.preamble)
                    .messages(context.iter().cloned().chain([event.prompt.clone()]))
                    .tools(self.tools.clone()),
            )
            .await
        {
            Ok(response) => response,
            Err(err) => {
                warn!("compaction skipped, the summary failed ({err:#})");
                return None;
            }
        };
        let summary = response.text();

        if summary.trim().is_empty() {
            warn!("compaction skipped, the model returned an empty summary");
            return None;
        }

        let summary = Summary {
            text: summary,
            covered,
        };
        self.recorder
            .note_compaction(summary.clone(), tokens_before, response.usage);
        self.state
            .lock()
            .expect("compactor state lock is never poisoned")
            .in_force = Some(summary.clone());
        info!("compacted {covered} leading messages");
        Some(summary)
    }
}

impl AgentHook for Compactor {
    async fn on_model_turn_finished(
        &self,
        _ctx: &HookContext,
        event: ModelTurnFinished<'_>,
    ) -> ModelTurnAction {
        self.state
            .lock()
            .expect("compactor state lock is never poisoned")
            .tokens = event.usage.total_tokens;
        ModelTurnAction::continue_run()
    }

    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        // a patch reaches only the call it is made for, so an in-force summary
        // is re-applied to every later call of the turn
        let (mut in_force, tokens) = {
            let state = self
                .state
                .lock()
                .expect("compactor state lock is never poisoned");
            (
                state.in_force.clone(),
                state
                    .tokens
                    .filter(|tokens| *tokens >= self.threshold_tokens),
            )
        };
        if let Some(tokens) = tokens {
            info!("summarizing the context at {tokens} tokens");
            // the new summary sees the last call's own view — the patched
            // context, the in-force summary standing for the messages it replaced
            let context = match &in_force {
                Some(summary) => summary.history(event.history),
                None => event.history.to_vec(),
            };
            in_force = self.summarize(&context, &event, tokens).await.or(in_force);
        }

        match in_force {
            Some(summary) => CompletionCallAction::patch(
                RequestPatch::new().history(summary.history(event.history)),
            ),
            None => CompletionCallAction::continue_run(),
        }
    }

    // a settled run's history is already cut; a stale `covered` would cut that
    // tail again — a run dropped before settling keeps its summary in force, and
    // the next turn starts from that same view
    async fn on_run_settled(&self, _ctx: &HookContext, event: RunSettled<'_>) {
        let mut state = self
            .state
            .lock()
            .expect("compactor state lock is never poisoned");
        // the tallied tokens belonged to the replaced transcript — forgotten,
        // they never make the next turn summarize its own summary
        if matches!(event.outcome, SettledOutcome::Error(_)) && state.in_force.is_some() {
            state.tokens = None;
        }
        state.in_force = None;
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use rig::{
        completion::{CompletionRequest, Usage},
        message::{AssistantContent, CallId, ToolName},
        prelude::*,
        test_utils::{MockStreamEvent, MockTurn},
        transcript::validate_canonical,
    };
    use serde_json::json;

    use super::*;
    use crate::test_utils::{PREAMBLE, TestAgent};

    fn scripted_turns(events: &[(&str, u64)]) -> Vec<Vec<MockStreamEvent>> {
        events
            .iter()
            .map(|(call, tokens)| {
                let mut turn = Vec::new();
                if !call.is_empty() {
                    turn.push(MockStreamEvent::tool_call(
                        *call,
                        "add",
                        json!({"x": 1, "y": 2}),
                    ));
                } else {
                    turn.push(MockStreamEvent::text("the answer"));
                }
                turn.push(MockStreamEvent::final_response_with_total_tokens(*tokens));
                turn
            })
            .collect()
    }

    fn history() -> Vec<Message> {
        vec![
            Message::user("old question"),
            Message::assistant("old answer"),
        ]
    }

    fn assert_canonical_transcript(request: &CompletionRequest) {
        assert_eq!(validate_canonical(&request.chat_history), Ok(()));
    }

    fn summarized(request: &CompletionRequest) -> bool {
        request.chat_history.iter().any(|message| {
            matches!(message, Message::User { content }
                if content.iter().any(|item| matches!(item,
                    rig::message::UserContent::Text(text) if text.text.contains("was compacted"))))
        })
    }

    fn calls_of(message: &Message) -> Vec<String> {
        let Message::Assistant(turn) = message else {
            return Vec::new();
        };
        turn.content
            .iter()
            .filter_map(|item| match item {
                AssistantContent::ToolCall(call) => Some(call.id.to_string()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_call_over_the_threshold_is_summarized_once() {
        let harness = TestAgent::new(
            "once",
            10_000,
            scripted_turns(&[("c1", 9_500), ("", 1_200)]),
            [MockTurn::text("the summary")],
        );

        harness.drive("add them", history()).await;

        assert_eq!(harness.summaries.requests().len(), 1);
        assert_canonical_transcript(&harness.calls.requests()[1]);
        assert_eq!(harness.recorder.take_notices(), ["the summary"]);
    }

    #[tokio::test]
    async fn the_summary_request_continues_the_agents_own_request() {
        let harness = TestAgent::new(
            "request",
            10_000,
            scripted_turns(&[("c1", 9_500), ("", 1_200)]),
            [MockTurn::text("the summary")],
        );

        harness.drive("add them", history()).await;

        let call = &harness.calls.requests()[0];
        let summary = &harness.summaries.requests()[0];
        assert_canonical_transcript(summary);
        assert_eq!(summary.tools, call.tools);
        assert!(summary.chat_history.starts_with(&call.chat_history));
        assert!(
            matches!(
                summary.chat_history.last(),
                Some(Message::User { content })
                    if content.last() == Some(&UserContent::text(SUMMARY_INSTRUCTION))
            ),
            "the summary request must end with the ask: {summary:?}"
        );
    }

    #[tokio::test]
    async fn the_summary_replaces_the_covered_prefix_only() {
        let harness = TestAgent::new(
            "prefix",
            10_000,
            scripted_turns(&[("c1", 9_500), ("", 1_200)]),
            [MockTurn::text("the summary")],
        );

        harness.drive("add them", history()).await;

        let sent = &harness.calls.requests()[1].chat_history;
        assert_eq!(sent[0], Message::system(PREAMBLE));
        assert!(summarized(&harness.calls.requests()[1]));
        assert_eq!(calls_of(&sent[2]), ["c1"]);
        assert!(
            matches!(sent.last(),
                Some(Message::User { content })
                    if content.iter().any(|item| matches!(item, UserContent::ToolResult(..)))),
            "the prompt answering the kept call stays last: {sent:?}"
        );
        assert_eq!(sent.len(), 4);
    }

    #[tokio::test]
    async fn a_turn_under_the_threshold_is_left_alone() {
        let harness = TestAgent::new(
            "under",
            10_000,
            scripted_turns(&[("", 8_900)]),
            [MockTurn::text("the summary")],
        );

        harness.drive("hi", history()).await;

        assert!(harness.summaries.requests().is_empty());
    }

    #[tokio::test]
    async fn a_failed_summary_is_retried_by_the_next_call_over_the_threshold() {
        let harness = TestAgent::new(
            "retry",
            10_000,
            scripted_turns(&[("c1", 9_500), ("c2", 9_500), ("", 1_200)]),
            [
                MockTurn::error("the provider is down"),
                MockTurn::text("the summary"),
            ],
        );

        harness.drive("add them", history()).await;

        let calls = harness.calls.requests();
        assert_eq!(harness.summaries.requests().len(), 2);
        assert!(!summarized(&calls[1]));
        assert!(summarized(&calls[2]));
        assert_canonical_transcript(&calls[2]);
    }

    #[test]
    fn a_cut_covers_the_prompt_but_never_an_unanswered_tool_call() {
        let call = Message::assistant("making a call");
        let result =
            Message::tool_result(CallId::from_wire("c1"), ToolName::new("add").unwrap(), "3");

        assert_eq!(
            cut_point(&[Message::user("q")], &Message::user("new")),
            Some(2)
        );
        assert_eq!(
            cut_point(&[Message::user("q"), call.clone()], &result),
            Some(1)
        );
        assert_eq!(cut_point(&[], &Message::user("new")), None);
        assert_eq!(cut_point(std::slice::from_ref(&result), &result), None);
    }

    #[tokio::test]
    async fn the_turn_after_a_dead_one_does_not_resummarize_the_summary() {
        let harness = TestAgent::new(
            "dead",
            10_000,
            [
                scripted_turns(&[("c1", 9_500)]).remove(0),
                vec![MockStreamEvent::error("provider exploded")],
                scripted_turns(&[("", 1_200)]).remove(0),
            ],
            [MockTurn::text("the summary")],
        );

        // this turn must die after its summary, without a FinalResponse
        let mut stream = harness.agent.prompt("add them").stream();
        while let Some(item) = stream.next().await {
            assert!(!matches!(item, Ok(MultiTurnStreamItem::FinalResponse(_))));
            if item.is_err() {
                break;
            }
        }
        assert_eq!(harness.summaries.requests().len(), 1);
        harness.drive("next", harness.recorder.live()).await;
        assert_eq!(harness.summaries.requests().len(), 1);
    }

    #[tokio::test]
    async fn the_compaction_line_lands_on_the_cut_the_log_must_rebuild() {
        let harness = TestAgent::new(
            "cut",
            10_000,
            scripted_turns(&[("c1", 9_500), ("", 1_200)]),
            [MockTurn::text("the summary")],
        );

        harness.drive("add them", Vec::new()).await;

        let lines: Vec<String> = std::fs::read_to_string(harness.dir.transcript())
            .expect("the cut's transcript is archived")
            .lines()
            .map(str::to_string)
            .collect();
        let kinds: Vec<&str> = lines
            .iter()
            .map(|l| l.split('"').nth(3).unwrap_or("?"))
            .collect();
        assert_eq!(
            kinds,
            ["message", "compaction", "message", "message", "message"],
            "{lines:?}"
        );
        let rebuilt = &lines[1..];
        assert!(
            rebuilt[0].contains("the summary")
                && rebuilt[1].contains("c1")
                && rebuilt[1].contains("\"role\":\"assistant\"")
                && rebuilt[2].contains("\"role\":\"user\"")
                && rebuilt[3].contains("the answer"),
            "the resume rule must rebuild the live request's history: {lines:?}"
        );
        let live = format!("{:?}", harness.recorder.live());
        assert!(
            live.contains("was compacted") && live.contains("c1"),
            "the live history must match the log's tail: {live}"
        );
    }

    #[tokio::test]
    async fn the_compaction_line_names_its_trigger_and_its_cost() {
        let harness = TestAgent::new(
            "cut-cost",
            10_000,
            scripted_turns(&[("c1", 9_500), ("", 1_200)]),
            [MockTurn::text("the summary").with_usage(
                Usage::new()
                    .input_tokens(9_000)
                    .output_tokens(200)
                    .total_tokens(9_200),
            )],
        );

        harness.drive("add them", Vec::new()).await;

        let line = std::fs::read_to_string(harness.dir.transcript())
            .expect("the cut's transcript is archived")
            .lines()
            .find(|line| line.contains("\"type\":\"compaction\""))
            .expect("the cut is archived as a compaction line")
            .to_string();
        let entry: serde_json::Value =
            serde_json::from_str(&line).expect("the compaction line parses");
        assert_eq!(entry["tokens_before"], 9_500);
        assert_eq!(entry["usage"]["total_tokens"], 9_200);
    }

    #[tokio::test]
    async fn a_compaction_on_the_first_call_of_a_turn_is_still_archived() {
        let harness = TestAgent::new(
            "turn-one-cut",
            10_000,
            scripted_turns(&[("", 9_500), ("", 1_200)]),
            [MockTurn::text("the summary")],
        );

        harness.drive("first", Vec::new()).await;
        harness.drive("second", harness.recorder.live()).await;

        let lines =
            std::fs::read_to_string(harness.dir.transcript()).expect("the transcript is archived");
        assert!(
            lines.contains("\"type\":\"compaction\""),
            "compaction on turn 1 must be archived: {lines}"
        );
        let live = format!("{:?}", harness.recorder.live());
        assert!(
            live.contains("was compacted") && !live.contains("first"),
            "live history must be cut by the turn-1 compaction: {live}"
        );
    }

    #[tokio::test]
    async fn the_turn_after_a_compacted_one_sends_the_whole_cut_history() {
        let harness = TestAgent::new(
            "tail",
            10_000,
            scripted_turns(&[("", 8_900), ("c1", 9_500), ("", 1_200), ("", 1_300)]),
            [MockTurn::text("the summary")],
        );

        harness.drive("first", Vec::new()).await;
        harness.drive("second", harness.recorder.live()).await;
        harness.drive("next", harness.recorder.live()).await;

        assert_eq!(harness.summaries.requests().len(), 1);
        let requests = harness.calls.requests();
        let after = requests.last().expect("the third turn makes its call");
        let history = format!("{:?}", after.chat_history);
        assert!(
            history.contains("c1") && history.contains("the answer"),
            "the whole tail the summary left must reach the next turn: {history}"
        );
    }
}
