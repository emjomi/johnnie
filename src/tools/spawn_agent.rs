use std::path::PathBuf;

use rig::{
    DynModel,
    operation::Completion,
    tool::{PortableTool, ToolExecutionError},
};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::{
    channels::oneshot::Oneshot,
    session::Session,
    tools::{SessionFacts, ToolName},
};

/// How many generations of subagents a chain may reach; a session at this
/// depth has lost enough of the original task to stop delegating.
const MAX_SUBAGENT_DEPTH: usize = 3;

const SUBAGENT_PREAMBLE: &str = "You are a subagent working on one delegated task: the task text is all you get, your final message all the caller ever sees. Decide sensible defaults on anything ambiguous and finish with a self-contained report — findings, decisions, follow-ups.";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SpawnAgentArgs {
    /// The complete task brief. The subagent starts from a clean slate, so
    /// include every piece of context the task needs.
    prompt: String,
    /// The tools to give the subagent.
    tools: Vec<ToolName>,
}

/// Delegates the task to a fresh subagent session and returns its final
/// report; the subagent shares this session's dir — its `run_bash`
/// workspace and the root's session log both live there.
pub struct SpawnAgent {
    /// The owning session's id: what the children it spawns record as
    /// their `parent_id`.
    parent_id: Uuid,
    model: DynModel<Completion>,
    context_size: u64,
    /// The owning session's dir, handed to the child as its own.
    dir: PathBuf,
    depth: usize,
    /// The caller's toolset: a subagent may only be given a subset of it.
    toolset: Vec<ToolName>,
}

impl SpawnAgent {
    pub fn new(facts: &SessionFacts) -> Self {
        Self {
            parent_id: facts.id,
            model: facts.model.clone(),
            context_size: facts.context_size,
            dir: facts.dir.to_path_buf(),
            depth: facts.depth,
            toolset: facts.toolset.to_vec(),
        }
    }
}

impl PortableTool for SpawnAgent {
    const NAME: &'static str = "spawn_agent";

    type Args = SpawnAgentArgs;
    type Output = String;
    // the default map_error passes a ToolExecutionError through to the model
    // verbatim, and every message here is guidance
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Delegate a self-contained task to an autonomous subagent that works \
         until done and returns its final report. Use for multi-step work \
         whose intermediate steps you do not need to see: research, broad \
         searches, sifting through files."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        let mut schema =
            serde_json::to_value(schemars::schema_for!(SpawnAgentArgs)).expect("invalid schema");
        // the model sees only its own tools to delegate, never the whole registry
        let items = schema["properties"]["tools"]["items"]
            .as_object_mut()
            .expect("schemars inlines the `ToolName` enum into `tools.items`");
        items.insert(
            "enum".to_string(),
            serde_json::to_value(&self.toolset).expect("`ToolName` always serializes"),
        );
        schema
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        if self.depth >= MAX_SUBAGENT_DEPTH {
            return Err(ToolExecutionError::refused(format!(
                "The maximum subagent depth ({MAX_SUBAGENT_DEPTH}) is reached. Do this work yourself."
            )));
        }
        let refused: Vec<&str> = args
            .tools
            .iter()
            .filter(|t| !self.toolset.contains(t))
            .map(|t| t.as_str())
            .collect();
        if !refused.is_empty() {
            let yours = self
                .toolset
                .iter()
                .map(|t| t.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(ToolExecutionError::refused(format!(
                "You cannot delegate {}: a subagent can only be given your own tools ({yours}).",
                refused.join(", ")
            )));
        }
        if args.prompt.trim().is_empty() {
            return Err(ToolExecutionError::refused(
                "The prompt is empty. Describe the complete task for the subagent.",
            ));
        }
        let session = Session::builder(
            Oneshot::new(args.prompt),
            SUBAGENT_PREAMBLE,
            self.model.clone(),
            self.context_size,
            args.tools,
        )
        .spawned_by(self.parent_id, self.depth, self.dir.clone());

        // a separate task: a panic must not reach the caller's session; and a
        // dropped JoinSet aborts its unfinished tasks, so dropping the call
        // drops a subagent nobody waits for anymore
        let mut tasks = JoinSet::new();
        tasks.spawn(async move { session.serve().await });
        let channel = tasks
            .join_next()
            .await
            .expect("the set holds exactly one task")
            .map_err(|err| {
                ToolExecutionError::other(format!("The subagent task crashed ({err:#})."))
            })?
            .map_err(|err| {
                ToolExecutionError::other(format!(
                    "The subagent failed to finish its task ({err:#})."
                ))
            })?;

        let report = channel.report.trim().to_string();
        if report.is_empty() {
            return Ok("The subagent finished without a final report.".to_string());
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use rig::test_utils::{MockCompletionModel, MockStreamEvent};

    use super::*;

    /// The dir of the test named `name`, pid-suffixed so a parallel test run
    /// (or another user's) must not clash.
    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("johnnie-spawn-test-{name}-{}", std::process::id()))
    }

    fn subagent(
        name: &str,
        turns: Vec<Vec<MockStreamEvent>>,
        toolset: Vec<ToolName>,
        depth: usize,
    ) -> SpawnAgent {
        let model = MockCompletionModel::from_stream_turns(turns).erase();
        SpawnAgent::new(&SessionFacts {
            id: Uuid::nil(),
            dir: &test_dir(name),
            model: &model,
            context_size: 10_000,
            depth,
            toolset: &toolset,
        })
    }

    fn transcript_of(name: &str) -> String {
        std::fs::read_to_string(test_dir(name).join("transcript.jsonl"))
            .expect("the subagent archived its transcript to the session's dir")
    }

    #[tokio::test]
    async fn returns_the_subagents_final_report() {
        let _ = std::fs::remove_dir_all(test_dir("report"));
        let agent = subagent(
            "report",
            vec![vec![
                MockStreamEvent::text("working"),
                MockStreamEvent::text(" done"),
                MockStreamEvent::final_response_with_default_usage(),
            ]],
            ToolName::ALL.to_vec(),
            0,
        );
        let args = SpawnAgentArgs {
            prompt: "do the thing".into(),
            tools: Vec::new(),
        };
        assert_eq!(agent.call(args).await.unwrap(), "working done");
        let transcript = transcript_of("report");
        assert!(
            transcript.contains("\"type\":\"message\"")
                && transcript.contains("do the thing")
                && transcript.contains("working done")
                && transcript.contains("\"parent\""),
            "the subagent's settled turn is archived, as its parent's child: \
             {transcript}"
        );
        std::fs::remove_dir_all(test_dir("report")).expect("the test's dir is removable");
    }

    #[tokio::test]
    async fn a_blank_prompt_is_refused_without_a_subagent() {
        let agent = subagent("blank", Vec::new(), ToolName::ALL.to_vec(), 0);
        let args = SpawnAgentArgs {
            prompt: " \n ".into(),
            tools: Vec::new(),
        };
        let err = agent.call(args).await.unwrap_err();
        assert!(
            err.is_refusal(),
            "an intentional decline is a refusal: {err}"
        );
        assert!(err.to_string().contains("prompt"), "{err}");
    }

    #[tokio::test]
    async fn a_subagent_at_the_maximum_depth_is_not_spawned() {
        let agent = subagent(
            "depth",
            Vec::new(),
            ToolName::ALL.to_vec(),
            MAX_SUBAGENT_DEPTH,
        );
        let args = SpawnAgentArgs {
            prompt: "do the thing".into(),
            tools: Vec::new(),
        };
        let err = agent.call(args).await.unwrap_err();
        assert!(
            err.is_refusal(),
            "an intentional decline is a refusal: {err}"
        );
        assert!(err.to_string().contains("depth"), "{err}");
    }

    #[tokio::test]
    async fn a_tool_the_parent_lacks_is_refused_without_a_subagent() {
        let agent = subagent("tools", Vec::new(), vec![ToolName::WebSearch], 0);
        let args = SpawnAgentArgs {
            prompt: "do the thing".into(),
            tools: vec![ToolName::RunBash],
        };
        let err = agent.call(args).await.unwrap_err();
        assert!(
            err.is_refusal(),
            "an intentional decline is a refusal: {err}"
        );
        let err = err.to_string();
        assert!(
            err.contains("run_bash"),
            "the refusal names what it refused: {err}"
        );
        assert!(
            err.contains("web_search"),
            "the refusal names what is allowed: {err}"
        );
    }

    #[test]
    fn the_tools_parameter_offers_only_the_parents_own_tools() {
        let agent = subagent(
            "schema",
            Vec::new(),
            vec![ToolName::WebSearch, ToolName::SpawnAgent],
            0,
        );
        let schema = agent.parameters();
        assert_eq!(
            schema["properties"]["tools"]["items"]["enum"],
            serde_json::json!(["web_search", "spawn_agent"]),
            "{schema}"
        );
    }

    /// A subagent with nothing to report still serves a real turn, so its
    /// session archives its transcript just like any other.
    #[tokio::test]
    async fn a_silent_subagent_reports_nothing() {
        let _ = std::fs::remove_dir_all(test_dir("silent"));
        let agent = subagent(
            "silent",
            vec![vec![MockStreamEvent::final_response_with_default_usage()]],
            ToolName::ALL.to_vec(),
            0,
        );
        let args = SpawnAgentArgs {
            prompt: "do the thing".into(),
            tools: Vec::new(),
        };
        assert_eq!(
            agent.call(args).await.unwrap(),
            "The subagent finished without a final report."
        );
        assert!(
            transcript_of("silent").contains("do the thing"),
            "a silent turn's prompt still reaches the log"
        );
        std::fs::remove_dir_all(test_dir("silent")).expect("the test's dir is removable");
    }
}
