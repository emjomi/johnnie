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

/// The page's findings, numbered from 1; DuckDuckGo hides its ad slots,
/// related-search blocks and no-results placeholder inside `.links_main`
/// too, so a container is a finding only with a non-empty title and an
/// openable link.
fn rendered_results(document: &Document) -> String {
    let lines: Vec<String> = document
        .select(".links_main")
        .iter()
        .filter_map(|result| {
            let link = result.select_single(".result__a");
            let raw_title = link.text();
            let title = raw_title.trim();
            if title.is_empty() {
                return None;
            }
            let raw_href = link.attr("href")?;
            let href = raw_href.trim();
            // a scheme-relative link is defensive: DuckDuckGo's own are absolute.
            let parsed = if href.starts_with("//") {
                reqwest::Url::parse(&format!("https:{href}"))
            } else {
                reqwest::Url::parse(href)
            }
            .ok()?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return None;
            }

            let raw_snippet = result.select_single(".result__snippet").text();
            let snippet = raw_snippet.trim();
            let head = format!("[{title}]({parsed})");
            Some(if snippet.is_empty() {
                head
            } else {
                format!("{head}: {snippet}")
            })
        })
        .enumerate()
        .map(|(i, line)| format!("{}. {line}", i + 1))
        .collect();

    if lines.is_empty() {
        "No results were found.".to_string()
    } else {
        lines.join("\n")
    }
}

impl PortableTool for WebSearch {
    const NAME: &'static str = "web_search";

    type Args = WebSearchArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Search the web via DuckDuckGo and return a list of results with titles, URLs, and snippets.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(WebSearchArgs))
            .expect("args schema always serializes to JSON")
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

        Ok(rendered_results(&Document::from(body)))
    }
}

#[cfg(test)]
mod tests {
    use dom_query::Document;

    use super::rendered_results;

    fn finding(title: &str, href: &str, snippet: &str) -> String {
        format!(
            "<div class=\"links_main\"><a class=\"result__a\" href=\"{href}\">{title}\
             </a><a class=\"result__snippet\">{snippet}</a></div>"
        )
    }

    fn slot(snippet: &str) -> String {
        format!("<div class=\"links_main\"><div class=\"result__snippet\">{snippet}</div></div>")
    }

    fn results(html: &str) -> String {
        rendered_results(&Document::from(html.to_string()))
    }

    #[test]
    fn an_ad_slot_without_a_link_is_not_a_result() {
        let html = slot("Ad") + &finding("Example", "https://example.org", "A finding.");

        assert_eq!(
            results(&html),
            "1. [Example](https://example.org/): A finding."
        );
    }

    #[test]
    fn an_empty_href_is_not_a_result() {
        let html = finding("Buy now", "", "Limited offer");

        assert_eq!(results(&html), "No results were found.");
    }

    #[test]
    fn a_hostless_href_is_not_a_result() {
        let html = finding("Bare", "//", "No host") + &finding("Scheme", "https://", "No host");

        assert_eq!(results(&html), "No results were found.");
    }

    #[test]
    fn a_scheme_relative_link_is_completed_with_https() {
        let html = finding("Example", "//example.org/a", "A finding.");

        assert_eq!(
            results(&html),
            "1. [Example](https://example.org/a): A finding."
        );
    }

    #[test]
    fn an_uppercase_scheme_is_still_openable() {
        let html = finding("Example", "HTTP://example.org/a", "A finding.");

        assert_eq!(
            results(&html),
            "1. [Example](http://example.org/a): A finding."
        );
    }

    #[test]
    fn control_chars_in_href_are_stripped_by_url_normalization() {
        let html = finding("Example", "https://example.org/\npath", "A finding.");

        assert_eq!(
            results(&html),
            "1. [Example](https://example.org/path): A finding."
        );
    }

    #[test]
    fn a_finding_without_a_snippet_has_no_trailing_colon() {
        let html = "<div class=\"links_main\"><a class=\"result__a\" href=\"https://example.org\">Title</a></div>";

        assert_eq!(results(html), "1. [Title](https://example.org/)");
    }

    #[test]
    fn a_mixed_list_is_numbered_without_gaps() {
        let html = finding("One", "https://example.org/one", "First.")
            + &slot("Ad")
            + &finding("Two", "//example.org/two", "Second.");

        assert_eq!(
            results(&html),
            "1. [One](https://example.org/one): First.\n2. [Two](https://example.org/two): Second."
        );
    }

    #[test]
    fn a_page_of_only_slots_answers_no_results() {
        assert_eq!(
            results(&(slot("Ad") + &slot("Related"))),
            "No results were found."
        );
    }
}
