use dom_query::Document;
use reqwest::{
    StatusCode,
    header::{ACCEPT, ACCEPT_LANGUAGE, ORIGIN, REFERER, USER_AGENT},
};
use rig::tool::PortableTool;

use super::COMMON_USER_AGENT;

const SEARCH_URL: &str = "https://html.duckduckgo.com/html/";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WebSearchArgs {
    /// The search query string. DuckDuckGo search operators (e.g. `site:`) are supported.
    query: String,
}

pub struct WebSearch;

impl PortableTool for WebSearch {
    const NAME: &'static str = "web_search";

    type Args = WebSearchArgs;
    type Output = String;
    type Error = reqwest::Error;

    fn description(&self) -> String {
        "Search the web via DuckDuckGo and return a list of results with titles, URLs, and snippets.".to_string()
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
            .header(ORIGIN, "https://html.duckduckgo.com")
            .send()
            .await?;

        let status = response.status();
        if status == StatusCode::ACCEPTED {
            return Ok(
                "DuckDuckGo blocked the request as a bot. Try again in a few minutes.".to_string(),
            );
        }
        if !status.is_success() {
            return Ok(format!("Request failed: {status}"));
        }

        let results = Document::from(response.text().await?)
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
            .collect::<Vec<_>>();

        Ok(if results.is_empty() {
            "No results were found.".to_string()
        } else {
            results.join("\n")
        })
    }
}
