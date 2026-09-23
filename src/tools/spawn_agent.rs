use rig::{
    completion::CompletionModel,
    tool::{PortableTool, ToolExecutionError},
};
use tokio::task::JoinSet;

use std::path::PathBuf;

use crate::{channels::oneshot::Oneshot, session::Session, tools::ToolName};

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
/// report; the subagent shares this session's `run_bash` tmp dir.
pub struct SpawnAgent<M> {
    model: M,
    context_size: u64,
    tmp_dir: PathBuf,
    /// The generation of the session this tool serves.
    depth: usize,
}

impl<M> SpawnAgent<M> {
    pub fn new(model: M, context_size: u64, tmp_dir: PathBuf, depth: usize) -> Self {
        Self {
            model,
            context_size,
            tmp_dir,
            depth,
        }
    }
}

impl<M> PortableTool for SpawnAgent<M>
where
    M: CompletionModel + Clone + Send + Sync + 'static,
{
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
        serde_json::to_value(schemars::schema_for!(SpawnAgentArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        if self.depth >= MAX_SUBAGENT_DEPTH {
            return Err(ToolExecutionError::refused(format!(
                "The maximum subagent depth ({MAX_SUBAGENT_DEPTH}) is reached. Do this work yourself."
            )));
        }
        if args.prompt.trim().is_empty() {
            return Err(ToolExecutionError::refused(
                "The prompt is empty. Describe the complete task for the subagent.",
            ));
        }
        let session = Session::new(
            self.model.clone(),
            self.context_size,
            Oneshot::new(args.prompt),
            SUBAGENT_PREAMBLE,
            args.tools,
            self.depth + 1,
            Some(self.tmp_dir.clone()),
        )
        .await
        .map_err(|err| {
            ToolExecutionError::other(format!("The subagent session failed to start ({err:#})."))
        })?;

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

    fn spawn_agent(turns: Vec<Vec<MockStreamEvent>>) -> SpawnAgent<MockCompletionModel> {
        SpawnAgent::new(
            MockCompletionModel::from_stream_turns(turns),
            10_000,
            std::env::temp_dir(),
            0,
        )
    }

    #[tokio::test]
    async fn returns_the_subagents_final_report() {
        let agent = spawn_agent(vec![vec![
            MockStreamEvent::text("working"),
            MockStreamEvent::text(" done"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let args = SpawnAgentArgs {
            prompt: "do the thing".into(),
            tools: Vec::new(),
        };
        assert_eq!(agent.call(args).await.unwrap(), "working done");
    }

    #[tokio::test]
    async fn a_blank_prompt_is_refused_without_a_subagent() {
        let agent = spawn_agent(Vec::new());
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
        let agent = SpawnAgent::new(
            MockCompletionModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new()),
            10_000,
            std::env::temp_dir(),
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
    async fn a_silent_subagent_reports_nothing() {
        let agent = spawn_agent(vec![vec![
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let args = SpawnAgentArgs {
            prompt: "do the thing".into(),
            tools: Vec::new(),
        };
        assert_eq!(
            agent.call(args).await.unwrap(),
            "The subagent finished without a final report."
        );
    }
}
