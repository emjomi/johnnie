use std::sync::{Arc, Mutex, MutexGuard};

use rig::{
    DynModel,
    agent::{
        AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, ModelTurnAction,
        ModelTurnFinished, RequestPatch,
    },
    completion::{CompletionRequest, ToolDefinition},
    message::{Message, UserContent},
    operation::Completion,
};
use tracing::{info, warn};

/// Compaction starts once the last model call reached this share of the
/// context; the margin is for the summary request itself.
const COMPACTION_THRESHOLD: f64 = 0.9;

const SUMMARY_INSTRUCTION: &str = "Summarize the conversation above so it can safely replace it for the next agent. \
Cover the goal, what is done, blockers, decisions, constraints, important context, next steps, and failed attempts. \
The next agent should be able to continue without asking the user again. \
Answer with the summary text alone.";

fn summary_message(summary: &str) -> Message {
    Message::user(format!(
        "The previous conversation was compacted. Use this summary as context:\n\n{summary}"
    ))
}

/// Whether `message` answers tool calls. A cut that drops the assistant message
/// making a call leaves its answer dangling, which OpenAI-style providers reject.
fn carries_tool_result(message: &Message) -> bool {
    matches!(
        message,
        Message::User { content }
            if content.iter().any(|item| matches!(item, UserContent::ToolResult(..)))
    )
}

/// How many leading `history` messages a summary may replace while the request
/// built on the remainder stays valid: a prompt of its own is covered too (rig
/// sends it with the request), a prompt answering a tool call keeps that call
/// and everything after it. A cut replacing nothing is refused.
fn cut_point(history: &[Message], prompt: &Message) -> Option<usize> {
    if !carries_tool_result(prompt) {
        return (!history.is_empty()).then_some(history.len() + 1);
    }
    (1..history.len())
        .rev()
        .find(|index| !carries_tool_result(&history[*index]))
}

/// A summary of the leading part of a transcript.
#[derive(Clone)]
pub struct Summary {
    text: String,
    /// Leading messages of the transcript (as rig sees it) the summary replaced.
    covered: usize,
}

impl Summary {
    /// Where the summary's cut falls within the messages the turn appended:
    /// `covered` counts the history the turn started from as well, while rig
    /// reports only what the turn appended, hence `input_len`.
    pub fn cut_in_run(&self, input_len: usize) -> usize {
        self.covered.saturating_sub(input_len)
    }

    /// The transcript as the model should see it: the summary, then the rest.
    fn history(&self, transcript: &[Message]) -> Vec<Message> {
        std::iter::once(summary_message(&self.text))
            .chain(
                transcript[self.covered.min(transcript.len())..]
                    .iter()
                    .cloned(),
            )
            .collect()
    }

    /// The transcript of the turn that follows: the summary, then what the run
    /// appended that the summary does not cover.
    pub fn persisted(&self, input_len: usize, run: Vec<Message>) -> Vec<Message> {
        std::iter::once(summary_message(&self.text))
            .chain(run.into_iter().skip(self.cut_in_run(input_len)))
            .collect()
    }

    /// The history a turn that never settled resumes from: rig reported none
    /// of its messages, so only the summary in force survives.
    pub fn resumed(&self) -> Vec<Message> {
        vec![summary_message(&self.text)]
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

#[derive(Default)]
struct CompactionState {
    /// `total_tokens` of the most recent model call; `None` while no call has
    /// reported a usage figure.
    tokens: Option<u64>,
    in_force: Option<Summary>,
    /// Summaries the session has not shown on its channel yet.
    notices: Vec<String>,
}

/// The one lock the state is reached through; a guard never crosses an `await`,
/// so a poisoned lock still holds usable values.
fn lock(state: &Mutex<CompactionState>) -> MutexGuard<'_, CompactionState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A session's handle on the compaction its agent hook performs.
pub struct Compaction(Arc<Mutex<CompactionState>>);

impl Compaction {
    /// Takes the summary in force, if one is: the session turns it into its
    /// history itself.
    pub fn take(&self) -> Option<Summary> {
        lock(&self.0).in_force.take()
    }

    /// Takes the summaries made since the last call: what the session shows
    /// on its channel.
    pub fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.0).notices)
    }

    /// Forgets the tallied tokens: a turn that resumed from a summary starts
    /// from a transcript far smaller than the tokens were tallied over, so
    /// they must not go on to trigger a summary of that summary.
    pub fn forget_tokens(&self) {
        lock(&self.0).tokens = None;
    }
}

/// An agent hook that, once a session agent's last model call nears the model's
/// limit, replaces the messages the model has already seen with a summary of
/// them, sent onwards as a request patch.
pub struct Compactor {
    model: DynModel<Completion>,
    /// A model call this large is close enough to the context to compact.
    threshold_tokens: u64,
    preamble: String,
    tools: Vec<ToolDefinition>,
    state: Arc<Mutex<CompactionState>>,
}

impl Compactor {
    /// `preamble` and `tools` must be the agent's own, in its order: the summary
    /// request continues the provider's own conversation, keeping prompt caching
    /// from re-reading the context.
    pub fn new(
        model: DynModel<Completion>,
        context_size: u64,
        preamble: &str,
        tools: Vec<ToolDefinition>,
    ) -> Self {
        Self {
            model,
            threshold_tokens: (context_size as f64 * COMPACTION_THRESHOLD) as u64,
            preamble: preamble.to_string(),
            tools,
            state: Arc::new(Mutex::new(CompactionState::default())),
        }
    }

    /// The handle the session follows the compaction through.
    pub fn handle(&self) -> Compaction {
        Compaction(self.state.clone())
    }

    /// Summarizes `context` — the messages of the model's last call, the summary
    /// in force standing for the ones it replaced. `None` on failure: the call
    /// goes on uncompacted and the next call over the threshold tries again.
    async fn summarize(
        &self,
        context: &[Message],
        event: &CompletionCallEvent<'_>,
    ) -> Option<Summary> {
        let Some(covered) = cut_point(event.history, event.prompt) else {
            warn!("compaction skipped, the transcript has no safe prefix to replace");
            return None;
        };

        let summary = match self
            .model
            .call(
                CompletionRequest::new(Message::user(SUMMARY_INSTRUCTION))
                    .preamble(&self.preamble)
                    .messages(context.iter().cloned().chain([event.prompt.clone()]))
                    .tools(self.tools.clone()),
            )
            .await
        {
            Ok(response) => response.text(),
            Err(err) => {
                warn!("compaction skipped, the summary failed ({err:#})");
                return None;
            }
        };

        if summary.trim().is_empty() {
            warn!("compaction skipped, the model returned an empty summary");
            return None;
        }

        let summary = Summary {
            text: summary,
            covered,
        };
        let mut state = lock(&self.state);
        state.in_force = Some(summary.clone());
        state.notices.push(summary.text.clone());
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
        lock(&self.state).tokens = event.usage.total_tokens;
        ModelTurnAction::continue_run()
    }

    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        // a patch rewrites only the call it is made for (rig records a turn's
        // messages apart from its request), so a summary made earlier in the
        // turn has to be re-applied to every later call of it
        let (mut in_force, tokens) = {
            let state = lock(&self.state);
            (
                state.in_force.clone(),
                state
                    .tokens
                    .filter(|tokens| *tokens >= self.threshold_tokens),
            )
        };
        if let Some(tokens) = tokens {
            info!("summarizing the context at {tokens} tokens");
            // summarizing over the context of the last call — the summary in
            // force standing for the messages it replaced — keeps a long,
            // tool-heavy turn inside the window, not just the first call
            let context = match &in_force {
                Some(summary) => summary.history(event.history),
                None => event.history.to_vec(),
            };
            in_force = self.summarize(&context, &event).await.or(in_force);
        }

        match in_force {
            Some(summary) => CompletionCallAction::patch(
                RequestPatch::new().history(summary.history(event.history)),
            ),
            None => CompletionCallAction::continue_run(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use futures::StreamExt;
    use rig::{
        agent::{Agent, AgentBuilder},
        completion::CompletionRequest,
        message::{AssistantContent, CallId, ToolName},
        prelude::*,
        test_utils::{MockCompletionModel, MockStreamEvent, MockTurn},
        tool::{PortableTool, tool_definition},
        transcript::validate_canonical,
    };
    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    const PREAMBLE: &str = "the preamble";

    #[derive(Deserialize, schemars::JsonSchema)]
    struct AddArgs {
        x: i32,
        y: i32,
    }

    /// Stands in for a session tool: a summary request advertises exactly what
    /// the agent advertises, so the test builds both from one definition.
    #[derive(Clone)]
    struct Add;

    impl PortableTool for Add {
        const NAME: &'static str = "add";
        type Args = AddArgs;
        type Output = String;
        type Error = Infallible;

        fn description(&self) -> String {
            "Add x and y together".to_string()
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::to_value(schemars::schema_for!(AddArgs)).expect("invalid schema")
        }

        async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
            Ok((args.x + args.y).to_string())
        }
    }

    struct Harness {
        agent: Agent,
        /// The agent's model: records the calls the hook let through.
        calls: MockCompletionModel,
        /// The model the hook summarizes with: records the summary requests.
        summaries: MockCompletionModel,
        /// The handle the session would follow the compaction through.
        compaction: Compaction,
    }

    /// A harness with `context_size` and scripted turns: `calls` is one entry per
    /// agent call, `summaries` one per summary the hook may ask for.
    fn harness(
        context_size: u64,
        calls: impl IntoIterator<Item = impl IntoIterator<Item = MockStreamEvent>>,
        summaries: impl IntoIterator<Item = MockTurn>,
    ) -> Harness {
        let add = Add;
        let agent_model = MockCompletionModel::from_stream_turns(calls);
        let summary_model = MockCompletionModel::from_turns(summaries);
        let compactor = Compactor::new(
            summary_model.clone().erase(),
            context_size,
            PREAMBLE,
            vec![tool_definition(&add)],
        );
        let compaction = compactor.handle();
        Harness {
            agent: AgentBuilder::new(agent_model.clone().erase())
                .preamble(PREAMBLE)
                .tool(add)
                .default_max_turns(4)
                .add_hook(compactor)
                .build(),
            calls: agent_model,
            summaries: summary_model,
            compaction,
        }
    }

    async fn drive(harness: &Harness, prompt: &str, history: Vec<Message>) {
        let mut stream = harness.agent.prompt(prompt).history(history).stream();
        while let Some(item) = stream.next().await {
            assert!(item.is_ok(), "the run failed: {item:?}");
        }
    }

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

    /// rig's own validator: the canonical-transcript rule OpenAI-style
    /// providers apply to whatever they are sent.
    fn assert_canonical_transcript(request: &CompletionRequest) {
        assert_eq!(validate_canonical(&request.chat_history), Ok(()));
    }

    fn summarized(request: &CompletionRequest) -> bool {
        request
            .chat_history
            .contains(&summary_message("the summary"))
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
        let harness = harness(
            10_000,
            scripted_turns(&[("c1", 9_500), ("", 1_200)]),
            [MockTurn::text("the summary")],
        );

        drive(&harness, "add them", history()).await;

        assert_eq!(harness.summaries.requests().len(), 1);
        assert_canonical_transcript(&harness.calls.requests()[1]);
        assert_eq!(harness.compaction.take_notices(), ["the summary"]);
    }

    #[tokio::test]
    async fn the_summary_request_continues_the_agents_own_request() {
        let harness = harness(
            10_000,
            scripted_turns(&[("c1", 9_500), ("", 1_200)]),
            [MockTurn::text("the summary")],
        );

        drive(&harness, "add them", history()).await;

        let call = &harness.calls.requests()[0];
        let summary = &harness.summaries.requests()[0];
        // the cut must not orphan a result from its call in the summary's own transcript either
        assert_canonical_transcript(summary);
        assert_eq!(summary.tools, call.tools);
        // the processed transcript stays the shared cache prefix; rig folds the
        // ask into the trailing user message, as its last block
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
        let harness = harness(
            10_000,
            scripted_turns(&[("c1", 9_500), ("", 1_200)]),
            [MockTurn::text("the summary")],
        );

        drive(&harness, "add them", history()).await;

        let sent = &harness.calls.requests()[1].chat_history;
        assert_eq!(sent[0], Message::system(PREAMBLE));
        assert_eq!(sent[1], summary_message("the summary"));
        // the call the prompt answers stays, and with it the request's tail
        assert_eq!(calls_of(&sent[2]), ["c1"]);
        assert!(carries_tool_result(sent.last().expect("a prompt")));
        assert_eq!(sent.len(), 4);
    }

    #[tokio::test]
    async fn a_turn_under_the_threshold_is_left_alone() {
        let harness = harness(
            10_000,
            scripted_turns(&[("", 8_900)]),
            [MockTurn::text("the summary")],
        );

        drive(&harness, "hi", history()).await;

        assert!(harness.summaries.requests().is_empty());
    }

    #[tokio::test]
    async fn a_failed_summary_is_retried_by_the_next_call_over_the_threshold() {
        let harness = harness(
            10_000,
            scripted_turns(&[("c1", 9_500), ("c2", 9_500), ("", 1_200)]),
            [
                MockTurn::error("the provider is down"),
                MockTurn::text("the summary"),
            ],
        );

        drive(&harness, "add them", history()).await;

        let calls = harness.calls.requests();
        assert_eq!(harness.summaries.requests().len(), 2);
        // the call right after the failed summary went out whole, the next one
        // over the threshold got the summary that finally arrived
        assert!(!summarized(&calls[1]));
        assert!(summarized(&calls[2]));
        assert_canonical_transcript(&calls[2]);
    }

    #[test]
    fn a_cut_covers_the_prompt_but_never_an_unanswered_tool_call() {
        let call = Message::assistant("making a call");
        let result =
            Message::tool_result(CallId::from_wire("c1"), ToolName::new("add").unwrap(), "3");

        // a prompt of its own is covered along with the whole history: rig sends
        // it with the request, so it is never asked about twice
        assert_eq!(
            cut_point(&[Message::user("q")], &Message::user("new")),
            Some(2)
        );
        // a prompt answering a call keeps the call it answers
        assert_eq!(
            cut_point(&[Message::user("q"), call.clone()], &result),
            Some(1)
        );
        // nothing left to replace: a summary would cost a call for no gain
        assert_eq!(cut_point(&[], &Message::user("new")), None);
        assert_eq!(cut_point(std::slice::from_ref(&result), &result), None);
    }

    #[tokio::test]
    async fn the_turn_after_a_dead_one_does_not_resummarize_the_summary() {
        let harness = harness(
            10_000,
            [
                scripted_turns(&[("c1", 9_500)]).remove(0),
                vec![MockStreamEvent::error("provider exploded")],
                scripted_turns(&[("", 1_200)]).remove(0),
            ],
            [MockTurn::text("the summary")],
        );

        // the turn dies after its summary, without a FinalResponse: the session
        // rebuilds its history as Session::turn does
        let mut stream = harness.agent.prompt("add them").history(history()).stream();
        while let Some(item) = stream.next().await {
            assert!(!matches!(item, Ok(MultiTurnStreamItem::FinalResponse(_))));
            if item.is_err() {
                break;
            }
        }
        assert_eq!(harness.summaries.requests().len(), 1);
        // as `Session::turn` settles a dead turn: the summary is its whole
        // history, and the tokens tallied for the transcript the summary
        // replaced are forgotten so that they cannot summarize the summary
        let in_force = harness
            .compaction
            .take()
            .expect("the summary survives the dead turn");
        harness.compaction.forget_tokens();
        drive(&harness, "next", in_force.resumed()).await;
        assert_eq!(harness.summaries.requests().len(), 1);
    }

    #[test]
    fn the_next_turn_keeps_what_the_summary_does_not_cover() {
        let summary = Summary {
            text: "the summary".to_string(),
            covered: 3,
        };
        let run = vec![
            Message::user("the question of the turn"),
            Message::assistant("a call"),
            Message::user("its result"),
            Message::assistant("the answer"),
        ];

        // `covered` counts the two messages the turn started from as well, so the
        // tail starts with the call the summary left standing
        assert_eq!(
            summary.persisted(2, run),
            vec![
                summary_message("the summary"),
                Message::assistant("a call"),
                Message::user("its result"),
                Message::assistant("the answer"),
            ]
        );
    }
}
