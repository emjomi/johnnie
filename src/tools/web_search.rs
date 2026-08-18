use dom_query::Document;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, ORIGIN, REFERER, USER_AGENT};
use rig::tool::PortableTool;

use super::COMMON_USER_AGENT;

const SEARCH_URL: &str = "https://html.duckduckgo.com/html/";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WebSearchArgs {
    /// The search query string.
    query: String,
}

pub struct WebSearch;

impl PortableTool for WebSearch {
    const NAME: &'static str = "web_search";

    type Args = WebSearchArgs;
    type Output = String;
    type Error = reqwest::Error;

    fn description(&self) -> String {
        "Search the web and returns a list of results with titles, URLs, and snippets.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(WebSearchArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let response = reqwest::Client::new()
            .post(SEARCH_URL)
            .form(&[("q", args.query)])
            .header(USER_AGENT, COMMON_USER_AGENT)
            .header(
                ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(ACCEPT_LANGUAGE, "ru-RU,ru;q=0.9,en-US;q=0.8,en;q=0.7")
            .header(REFERER, "https://html.duckduckgo.com/")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(ORIGIN, "https://html.duckduckgo.com")
            .send()
            .await?;

        Ok(Document::from(response.text().await?)
            .select(".links_main")
            .iter()
            .enumerate()
            .map(|(i, result)| {
                let link = result.select_single(".result__a");
                format!(
                    "{}. [{}]({}): {}",
                    i + 1,
                    link.text(),
                    link.attr("href").unwrap_or_default(),
                    result.select_single(".result__snippet").text(),
                )
            })
            .collect::<Vec<String>>()
            .join("\n"))
    }
}
