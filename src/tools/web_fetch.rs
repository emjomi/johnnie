use dom_query::Document;
use reqwest::header::{CONTENT_TYPE, USER_AGENT};
use rig::tool::PortableTool;

use super::COMMON_USER_AGENT;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WebFetchArgs {
    /// The webpage URL to fetch content from.
    url: String,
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
        let response = reqwest::Client::new()
            .get(&args.url)
            .header(USER_AGENT, COMMON_USER_AGENT)
            .send()
            .await?;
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
        let body = response.text().await?;

        Ok(if content_type.starts_with("text/plain") {
            body
        } else if content_type.starts_with("application/json") {
            serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|json| serde_json::to_string_pretty(&json).ok())
                .map(|pretty| format!("```json\n{}\n```", pretty))
                .unwrap_or(body)
        } else {
            Document::from(body)
                .md(Some(&["script", "style", "nav", "header", "footer"]))
                .to_string()
        })
    }
}
