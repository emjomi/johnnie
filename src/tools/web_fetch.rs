use dom_query::Document;
use reqwest::header::USER_AGENT;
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
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let body = response.text().await?;

        if content_type.to_ascii_lowercase().contains("html") {
            Ok(Document::from(body)
                .md(Some(&["script", "style", "nav", "header", "footer"]))
                .to_string())
        } else {
            Ok(body.to_string())
        }
    }
}
