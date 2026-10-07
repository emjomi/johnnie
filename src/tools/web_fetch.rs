use dom_query::Document;
use reqwest::header::{CONTENT_TYPE, USER_AGENT};
use rig::tool::PortableTool;

use super::{COMMON_USER_AGENT, TOOL_OUTPUT_LIMIT, WEB_CLIENT, web_timeout_message};

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WebFetchArgs {
    /// The webpage URL to fetch content from.
    url: String,
    /// Character offset to start reading from (default: 0)
    start_index: Option<usize>,
}

pub struct WebFetch;

impl PortableTool for WebFetch {
    const NAME: &'static str = "web_fetch";

    type Args = WebFetchArgs;
    type Output = String;
    type Error = reqwest::Error;

    fn description(&self) -> String {
        "Fetch and extract the main text content from a webpage.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(WebFetchArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let response = match WEB_CLIENT
            .get(&args.url)
            .header(USER_AGENT, COMMON_USER_AGENT)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => return web_timeout_message(&err).ok_or(err),
        };
        let status = response.status();

        if !status.is_success() {
            return Ok(format!("Request failed: {status}"));
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => return web_timeout_message(&err).ok_or(err),
        };

        let content = if content_type.starts_with("text/plain") {
            body
        } else if content_type.starts_with("application/json") {
            serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|json| serde_json::to_string_pretty(&json).ok())
                .unwrap_or(body)
        } else {
            Document::from(body)
                .md(Some(&["script", "style", "nav", "header", "footer"]))
                .to_string()
        };

        let total = content.chars().count();
        let start = args.start_index.unwrap_or(0).min(total);

        Ok(if total - start > TOOL_OUTPUT_LIMIT {
            let end = start + TOOL_OUTPUT_LIMIT;
            format!(
                "Webpage content too long. Pass `start_index={end}` to continue. \
                Characters {start}-{end} of {total}:\n\n{}",
                content
                    .chars()
                    .skip(start)
                    .take(TOOL_OUTPUT_LIMIT)
                    .collect::<String>()
            )
        } else {
            content
        })
    }
}
