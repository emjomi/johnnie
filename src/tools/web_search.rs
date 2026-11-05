use dom_query::Document;
use reqwest::{
    StatusCode,
    header::{ACCEPT, ACCEPT_LANGUAGE, ORIGIN, REFERER, USER_AGENT},
};
use rig::tool::{PortableTool, ToolExecutionError};

use super::{COMMON_USER_AGENT, WEB_CLIENT, web_error, web_status_error};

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
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Search the web via DuckDuckGo and return a list of results with titles, URLs, and snippets.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(WebSearchArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let response = match WEB_CLIENT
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
            .await
        {
            Ok(response) => response,
            Err(err) => return Err(web_error(err)),
        };

        let status = response.status();
        if status == StatusCode::ACCEPTED {
            return Err(ToolExecutionError::rate_limited(
                "DuckDuckGo blocked the request as a bot. Try again in a few minutes.",
            ));
        }
        if !status.is_success() {
            return Err(web_status_error(status));
        }

        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => return Err(web_error(err)),
        };
        let results = Document::from(body)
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
