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
    tools::{EgressPolicy, SessionFacts, ToolName},
};

// a session this many generations down has lost enough of the original task
// to stop delegating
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

pub struct SpawnAgent {
    parent_id: Uuid,
    model: DynModel<Completion>,
    context_size: u64,
    dir: PathBuf,
    depth: usize,
    toolset: Vec<ToolName>,
    allowed_hosts: EgressPolicy,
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
            allowed_hosts: facts.allowed_hosts.clone(),
        }
    }
}

impl PortableTool for SpawnAgent {
    const NAME: &'static str = "spawn_agent";

    type Args = SpawnAgentArgs;
    type Output = String;
    // rig's default map_error hands a ToolExecutionError to the model verbatim,
    // and every message here is guidance for it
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
        // narrow the inlined enum to the caller's own tools, as the model may not
        // delegate what it does not have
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
            self.allowed_hosts.clone(),
        )
        .spawned_by(self.parent_id, self.depth, self.dir.clone());

        // a separate task, so a panic cannot reach the caller's session and a
        // dropped JoinSet aborts the subagent nobody waits for anymore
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
    use crate::test_utils::TestDir;

    fn transcript_of(dir: &TestDir) -> String {
        std::fs::read_to_string(dir.transcript())
            .expect("the subagent archived its transcript to the session's dir")
    }

    fn subagent(
        dir: &TestDir,
        turns: Vec<Vec<MockStreamEvent>>,
        toolset: Vec<ToolName>,
        depth: usize,
    ) -> SpawnAgent {
        let model = MockCompletionModel::from_stream_turns(turns).erase();
        let allowed_hosts = EgressPolicy::default();
        SpawnAgent::new(&SessionFacts {
            id: Uuid::nil(),
            dir: dir.path(),
            model: &model,
            context_size: 10_000,
            depth,
            toolset: &toolset,
            allowed_hosts: &allowed_hosts,
        })
    }

    #[tokio::test]
    async fn returns_the_subagents_final_report() {
        let dir = TestDir::new("report");
        let agent = subagent(
            &dir,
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
        let transcript = transcript_of(&dir);
        assert!(
            transcript.contains("\"type\":\"message\"")
                && transcript.contains("do the thing")
                && transcript.contains("working done")
                && transcript.contains("\"parent_id\""),
            "the subagent's settled turn is archived, as its parent's child: \
             {transcript}"
        );
    }

    #[tokio::test]
    async fn subagent_run_bash_inherits_allowed_hosts() {
        let dir = TestDir::new("inherited-hosts");
        let model = MockCompletionModel::from_stream_turns(vec![vec![
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let host = "packages.example:8443";
        let agent = SpawnAgent::new(&SessionFacts {
            id: Uuid::nil(),
            dir: dir.path(),
            model: &model.clone().erase(),
            context_size: 10_000,
            depth: 0,
            toolset: &[ToolName::RunBash],
            allowed_hosts: &std::iter::once(host.parse().unwrap()).collect(),
        });
        agent
            .call(SpawnAgentArgs {
                prompt: "describe your tools".into(),
                tools: vec![ToolName::RunBash],
            })
            .await
            .unwrap();

        let requests = model.requests();
        let bash = requests[0]
            .tools
            .iter()
            .find(|tool| tool.name == "run_bash")
            .expect("the child receives run_bash");
        assert!(bash.description.contains(host), "{}", bash.description);
    }

    #[tokio::test]
    async fn a_blank_prompt_is_refused_without_a_subagent() {
        let agent = subagent(
            &TestDir::new("blank"),
            Vec::new(),
            ToolName::ALL.to_vec(),
            0,
        );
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
            &TestDir::new("depth"),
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
        let agent = subagent(
            &TestDir::new("tools"),
            Vec::new(),
            vec![ToolName::WebSearch],
            0,
        );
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
            &TestDir::new("schema"),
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

    #[tokio::test]
    async fn a_silent_subagent_reports_nothing() {
        let dir = TestDir::new("silent");
        let agent = subagent(
            &dir,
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
            transcript_of(&dir).contains("do the thing"),
            "a silent turn's prompt still reaches the log"
        );
    }
}
