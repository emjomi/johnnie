pub mod run_bash;
pub mod spawn_agent;
pub mod web_fetch;
pub mod web_search;

use std::{path::PathBuf, sync::Arc};

use rig::{
    completion::CompletionModel,
    tool::{
        IntoToolOutput, PortableDynamicTool, PortableTool, ToolExecutionError,
        portable_tool_definition,
    },
};
use schemars::JsonSchema;
use serde::Deserialize;

pub const COMMON_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
pub const TOOL_OUTPUT_LIMIT: usize = 8_000;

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

    /// Builds the tool; only `spawn_agent` cares about `depth`.
    pub fn into_tool<M>(
        self,
        model: &M,
        context_size: u64,
        tmp_dir: PathBuf,
        depth: usize,
    ) -> PortableDynamicTool
    where
        M: CompletionModel + Clone + Send + Sync + 'static,
    {
        match self {
            Self::RunBash => into_dynamic(run_bash::RunBash::new(tmp_dir)),
            Self::WebFetch => into_dynamic(web_fetch::WebFetch),
            Self::WebSearch => into_dynamic(web_search::WebSearch),
            Self::SpawnAgent => into_dynamic(spawn_agent::SpawnAgent::new(
                model.clone(),
                context_size,
                tmp_dir,
                depth,
            )),
        }
    }
}

// the callback is `'static` and `Fn`, so the tool rides an `Arc`, cloned into each call
fn into_dynamic<T>(tool: T) -> PortableDynamicTool
where
    T: PortableTool + 'static,
{
    let definition = portable_tool_definition(&tool);
    let tool = Arc::new(tool);
    PortableDynamicTool::new(
        definition.name,
        definition.description,
        definition.parameters,
        move |args| {
            let tool = tool.clone();
            Box::pin(async move {
                let args = serde_json::from_value(args).map_err(|err| {
                    ToolExecutionError::invalid_args(format!(
                        "invalid {} arguments: {err}",
                        T::NAME
                    ))
                })?;
                tool.call(args)
                    .await
                    .map_err(|err| tool.map_error(err))?
                    .into_tool_output()
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use rig::{
        test_utils::{MockCompletionModel, MockStreamEvent},
        tool::{PortableTool, ToolErrorKind},
    };

    use super::{ToolName, run_bash, spawn_agent, web_fetch, web_search};

    #[test]
    fn tool_names_deserialize_from_the_tools_wire_names() {
        let named = [
            (ToolName::RunBash, run_bash::RunBash::NAME),
            (ToolName::WebFetch, web_fetch::WebFetch::NAME),
            (ToolName::WebSearch, web_search::WebSearch::NAME),
            (
                ToolName::SpawnAgent,
                spawn_agent::SpawnAgent::<MockCompletionModel>::NAME,
            ),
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
    async fn invalid_args_are_refused_against_the_tool_name() {
        let model = MockCompletionModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new());
        let tool = ToolName::SpawnAgent.into_tool(&model, 10_000, std::env::temp_dir(), 0);
        let err = tool
            .execute(serde_json::json!({ "tools": [] }))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ToolErrorKind::InvalidArgs);
        assert!(
            err.message().contains("spawn_agent"),
            "the refusal must name the tool: {}",
            err.message()
        );
    }
}
