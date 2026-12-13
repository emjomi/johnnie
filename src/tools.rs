mod content;
pub mod read_file;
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
    tool::{PortableTool, ToolErrorKind, ToolExecutionError, server::ToolServer},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) use content::{
    Content, MAX_CONTENT_BYTES, Pagination, TOOL_TEXT_LIMIT, carried_image_types,
};
pub(crate) use run_bash::EgressPolicy;

pub const COMMON_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

// the path the session workspace is known by inside the sandbox —
// `run_bash` binds it there, `read_file` maps paths under it back
pub const SANDBOX_WORKSPACE: &str = "/tmp";

const WEB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WEB_TIMEOUT: Duration = Duration::from_secs(30);

pub static WEB_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(WEB_CONNECT_TIMEOUT)
        .timeout(WEB_TIMEOUT)
        .build()
        .expect("`WEB_CLIENT` is built from statically valid settings")
});

// both web tools' reqwest error. A connect timeout is reqwest's only error
// that is a timeout and a connect failure at once, so it is matched first and
// claims the connect deadline
pub fn web_error(err: reqwest::Error) -> ToolExecutionError {
    match err {
        err if err.is_timeout() && err.is_connect() => ToolExecutionError::timeout(format!(
            "The page did not connect within {}s.",
            WEB_CONNECT_TIMEOUT.as_secs()
        )),
        err if err.is_timeout() => ToolExecutionError::timeout(format!(
            "The page did not answer within {}s.",
            WEB_TIMEOUT.as_secs()
        )),
        err if err.is_connect() => ToolExecutionError::network("The page could not be reached."),
        err => ToolExecutionError::from_error(err),
    }
}

pub fn web_status_error(status: reqwest::StatusCode) -> ToolExecutionError {
    let kind = match status {
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            ToolErrorKind::PermissionDenied
        }
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE => ToolErrorKind::NotFound,
        reqwest::StatusCode::TOO_MANY_REQUESTS => ToolErrorKind::RateLimited,
        _ if status.is_server_error() => ToolErrorKind::Provider,
        _ => ToolErrorKind::Other,
    };
    ToolExecutionError::new(kind, format!("Request failed: {status}"))
}

pub struct SessionFacts<'a> {
    pub id: Uuid,
    pub dir: &'a Path,
    pub model: &'a DynModel<Completion>,
    pub context_size: u64,
    pub depth: usize,
    pub toolset: &'a [ToolName],
    pub allowed_hosts: &'a EgressPolicy,
}

impl SessionFacts<'_> {
    fn workspace(&self) -> PathBuf {
        self.dir.join("workspace")
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, schemars::JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum ToolName {
    ReadFile,
    RunBash,
    WebFetch,
    WebSearch,
    SpawnAgent,
}

impl ToolName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadFile => read_file::ReadFile::NAME,
            Self::RunBash => run_bash::RunBash::NAME,
            Self::WebFetch => web_fetch::WebFetch::NAME,
            Self::WebSearch => web_search::WebSearch::NAME,
            Self::SpawnAgent => spawn_agent::SpawnAgent::NAME,
        }
    }

    pub fn register(self, server: ToolServer, facts: &SessionFacts) -> ToolServer {
        match self {
            Self::ReadFile => server.tool(read_file::ReadFile::new(facts.workspace())),
            Self::RunBash => server.tool(run_bash::RunBash::new(
                facts.workspace(),
                facts.allowed_hosts.clone(),
            )),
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

    use super::EgressPolicy;
    use super::{
        ToolName, Uuid, read_file, run_bash, spawn_agent, web_fetch, web_search, web_status_error,
    };
    use crate::test_utils::all_tools;

    #[test]
    fn a_failed_status_becomes_the_error_kind_its_status_names() {
        let failed = [
            (
                reqwest::StatusCode::UNAUTHORIZED,
                ToolErrorKind::PermissionDenied,
            ),
            (
                reqwest::StatusCode::FORBIDDEN,
                ToolErrorKind::PermissionDenied,
            ),
            (reqwest::StatusCode::NOT_FOUND, ToolErrorKind::NotFound),
            (reqwest::StatusCode::GONE, ToolErrorKind::NotFound),
            (
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                ToolErrorKind::RateLimited,
            ),
            (
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                ToolErrorKind::Provider,
            ),
            (
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                ToolErrorKind::Provider,
            ),
            (reqwest::StatusCode::BAD_REQUEST, ToolErrorKind::Other),
        ];
        for (status, kind) in failed {
            let err = web_status_error(status);
            assert_eq!(err.kind(), kind, "{status}");
            assert!(err.to_string().contains("Request failed"), "{err}");
        }
    }

    #[test]
    fn tool_names_deserialize_from_the_tools_wire_names() {
        let named = [
            (ToolName::ReadFile, read_file::ReadFile::NAME),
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
        let allowed_hosts = EgressPolicy::default();
        let all = all_tools();
        let facts = super::SessionFacts {
            id: Uuid::nil(),
            dir: std::path::Path::new("/tmp"),
            model: &model,
            context_size: 10_000,
            depth: 0,
            toolset: &all,
            allowed_hosts: &allowed_hosts,
        };
        let handle = ToolName::SpawnAgent
            .register(ToolServer::new(), &facts)
            .run();
        let result = handle
            .execute("spawn_agent", r#"{"tools": []}"#, &mut ToolContext::new())
            .await;
        assert!(
            result.is_error_kind(ToolErrorKind::InvalidArgs),
            "{result:?}"
        );
    }

    #[test]
    fn pagination_flattens_into_reader_schemas() {
        let read_schema = read_file::ReadFile::new(std::path::PathBuf::new()).parameters();
        let fetch_schema = web_fetch::WebFetch.parameters();

        for (schema, required) in [(read_schema, "path"), (fetch_schema, "url")] {
            let props = schema["properties"].as_object().unwrap();
            assert!(props.contains_key(required), "{schema}");
            assert!(props.contains_key("start"), "{schema}");
            assert!(props.contains_key("limit"), "{schema}");
            assert_eq!(props["start"]["minimum"], 1, "{schema}");
            assert_eq!(props["limit"]["minimum"], 1, "{schema}");
            assert!(props["limit"].get("maximum").is_none(), "{schema}");
            assert!(!props.contains_key("pagination"), "{schema}");
            assert_eq!(schema["required"], serde_json::json!([required]));
        }
    }
}
