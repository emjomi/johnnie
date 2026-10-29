pub mod run_bash;
pub mod spawn_agent;
pub mod web_fetch;
pub mod web_search;

use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

use rig::{
    DynModel,
    operation::Completion,
    tool::{PortableTool, server::ToolServer},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const COMMON_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
pub const TOOL_OUTPUT_LIMIT: usize = 8_000;

const WEB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The whole-request timeout, body read included.
const WEB_TIMEOUT: Duration = Duration::from_secs(30);

pub static WEB_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(WEB_CONNECT_TIMEOUT)
        .timeout(WEB_TIMEOUT)
        .build()
        .expect("`WEB_CLIENT` is built from statically valid settings")
});

/// What a web tool answers a timed-out request with, `None` for every other
/// error: a connect timeout is the only error that is a connect failure and a
/// timeout at once.
pub fn web_timeout_message(err: &reqwest::Error) -> Option<String> {
    match err {
        err if err.is_connect() && err.is_timeout() => Some(format!(
            "The page did not connect within {}s.",
            WEB_CONNECT_TIMEOUT.as_secs()
        )),
        err if err.is_timeout() => Some(format!(
            "The page did not answer within {}s.",
            WEB_TIMEOUT.as_secs()
        )),
        _ => None,
    }
}

/// The session's facts `ToolName::register` bakes into the tools that need them.
pub struct SessionFacts<'a> {
    /// the session's own id: `spawn_agent` hands it to its children as their parent
    pub id: Uuid,
    /// the session's dir: `run_bash` works in its `workspace/` subdir,
    /// `spawn_agent` hands the dir itself to its children
    pub dir: &'a Path,
    pub model: &'a DynModel<Completion>,
    pub context_size: u64,
    pub depth: usize,
    /// the session's whole toolset: a tool may never act beyond it
    pub toolset: &'a [ToolName],
}

impl SessionFacts<'_> {
    fn workspace(&self) -> PathBuf {
        self.dir.join("workspace")
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum ToolName {
    RunBash,
    WebFetch,
    WebSearch,
    SpawnAgent,
}

impl ToolName {
    pub const ALL: [ToolName; 4] = [
        Self::RunBash,
        Self::WebFetch,
        Self::WebSearch,
        Self::SpawnAgent,
    ];

    /// The wire name of the tool this name builds.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RunBash => run_bash::RunBash::NAME,
            Self::WebFetch => web_fetch::WebFetch::NAME,
            Self::WebSearch => web_search::WebSearch::NAME,
            Self::SpawnAgent => spawn_agent::SpawnAgent::NAME,
        }
    }

    /// Builds the tool and adds it to `server`, baking the `facts` into
    /// the tools that need them.
    pub fn register(self, server: ToolServer, facts: &SessionFacts) -> ToolServer {
        match self {
            Self::RunBash => server.tool(run_bash::RunBash::new(facts.workspace())),
            Self::WebFetch => server.tool(web_fetch::WebFetch),
            Self::WebSearch => server.tool(web_search::WebSearch),
            Self::SpawnAgent => server.tool(spawn_agent::SpawnAgent::new(facts)),
        }
    }
}

#[cfg(test)]
mod tests {
    use rig::{
        test_utils::{MockCompletionModel, MockStreamEvent},
        tool::{PortableTool, ToolContext, ToolErrorKind, server::ToolServer},
    };

    use super::{ToolName, Uuid, run_bash, spawn_agent, web_fetch, web_search};

    #[test]
    fn tool_names_deserialize_from_the_tools_wire_names() {
        let named = [
            (ToolName::RunBash, run_bash::RunBash::NAME),
            (ToolName::WebFetch, web_fetch::WebFetch::NAME),
            (ToolName::WebSearch, web_search::WebSearch::NAME),
            (ToolName::SpawnAgent, spawn_agent::SpawnAgent::NAME),
        ];
        for (tool_name, expected) in named {
            assert_eq!(
                serde_json::from_str::<ToolName>(&format!("\"{expected}\"")).unwrap(),
                tool_name
            );
        }
        assert!(serde_json::from_str::<ToolName>("\"websearch\"").is_err());
    }

    #[tokio::test]
    async fn args_failing_the_schema_are_refused_as_invalid() {
        let model =
            MockCompletionModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new()).erase();
        let facts = super::SessionFacts {
            id: Uuid::nil(),
            dir: std::path::Path::new("/tmp"),
            model: &model,
            context_size: 10_000,
            depth: 0,
            toolset: &ToolName::ALL,
        };
        let handle = ToolName::SpawnAgent
            .register(ToolServer::new(), &facts)
            .run();
        // `prompt` is missing: rig fails the schema before the tool ever runs
        let result = handle
            .execute("spawn_agent", r#"{"tools": []}"#, &mut ToolContext::new())
            .await;
        assert!(
            result.is_error_kind(ToolErrorKind::InvalidArgs),
            "{result:?}"
        );
    }
}
