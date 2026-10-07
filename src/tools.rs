pub mod run_bash;
pub mod spawn_agent;
pub mod web_fetch;
pub mod web_search;

use std::{path::PathBuf, sync::LazyLock, time::Duration};

use rig::{DynModel, operation::Completion, tool::server::ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;

pub const COMMON_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
pub const TOOL_OUTPUT_LIMIT: usize = 8_000;

const WEB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The whole-request timeout, body read included.
const WEB_TIMEOUT: Duration = Duration::from_secs(30);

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

pub static WEB_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(WEB_CONNECT_TIMEOUT)
        .timeout(WEB_TIMEOUT)
        .build()
        .expect("`WEB_CLIENT` is built from statically valid settings")
});

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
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

    /// Builds the tool and adds it to `server`, capturing the session's id,
    /// workspace, model and generation into the tools that need them.
    pub fn register(
        self,
        server: ToolServer,
        id: &str,
        workspace: PathBuf,
        model: &DynModel<Completion>,
        context_size: u64,
        depth: usize,
    ) -> ToolServer {
        match self {
            Self::RunBash => server.tool(run_bash::RunBash::new(workspace)),
            Self::WebFetch => server.tool(web_fetch::WebFetch),
            Self::WebSearch => server.tool(web_search::WebSearch),
            Self::SpawnAgent => server.tool(spawn_agent::SpawnAgent::new(
                model.clone(),
                context_size,
                id.to_string(),
                depth,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use rig::{
        test_utils::{MockCompletionModel, MockStreamEvent},
        tool::{PortableTool, ToolContext, ToolErrorKind, server::ToolServer},
    };

    use super::{ToolName, run_bash, spawn_agent, web_fetch, web_search};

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
        let handle = ToolName::SpawnAgent
            .register(
                ToolServer::new(),
                "test",
                std::env::temp_dir(),
                &model,
                10_000,
                0,
            )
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
