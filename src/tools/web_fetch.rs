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

        Ok(paginate(&content, args.start_index))
    }
}

/// The page of `content` from `start_index`, at most `TOOL_OUTPUT_LIMIT`
/// characters, with a hint where to continue when the cut left a remainder out.
fn paginate(content: &str, start_index: Option<usize>) -> String {
    let total = content.chars().count();
    let start = start_index.unwrap_or(0);

    if start >= total {
        return format!(
            "Nothing to read at start_index {start}: the document has {total} characters."
        );
    }

    let page: String = content
        .chars()
        .skip(start)
        .take(TOOL_OUTPUT_LIMIT)
        .collect();
    let end = start + page.chars().count();

    if end == total {
        page
    } else {
        format!(
            "Webpage content too long. Pass `start_index={end}` to continue. \
            Characters {start}-{} of {total}:\n\n{page}",
            end - 1,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{TOOL_OUTPUT_LIMIT, paginate};

    fn doc(chars: usize) -> String {
        (0..chars)
            .map(|i| (b'a' + (i % 26) as u8) as char)
            .collect()
    }

    fn body(page: &str) -> &str {
        page.split_once(":\n\n").map_or(page, |(_, body)| body)
    }

    #[test]
    fn content_up_to_the_limit_comes_back_untouched() {
        let content = doc(TOOL_OUTPUT_LIMIT);
        assert_eq!(paginate(&content, None), content);
    }

    #[test]
    fn a_cut_page_points_at_the_next_start_index() {
        let content = doc(TOOL_OUTPUT_LIMIT * 3);
        let page = paginate(&content, Some(0));
        assert_eq!(body(&page).chars().count(), TOOL_OUTPUT_LIMIT);
        assert!(
            page.starts_with(&format!(
                "Webpage content too long. Pass `start_index={TOOL_OUTPUT_LIMIT}` to \
                continue. Characters 0-{} of {}:",
                TOOL_OUTPUT_LIMIT - 1,
                TOOL_OUTPUT_LIMIT * 3
            )),
            "{page}"
        );
    }

    #[test]
    fn the_last_page_carries_no_hint() {
        let content = doc(TOOL_OUTPUT_LIMIT * 3 + 10);
        let last = paginate(&content, Some(TOOL_OUTPUT_LIMIT * 3));
        assert_eq!(last.chars().count(), 10, "the whole document came back");
        assert!(!last.contains("start_index"), "{last}");
    }

    #[test]
    fn a_start_index_at_or_past_the_end_is_reported_as_nothing_to_read() {
        assert_eq!(
            paginate(&doc(100), Some(100)),
            "Nothing to read at start_index 100: the document has 100 characters."
        );
        assert_eq!(
            paginate(&doc(100), Some(500)),
            "Nothing to read at start_index 500: the document has 100 characters."
        );
        assert_eq!(
            paginate("", None),
            "Nothing to read at start_index 0: the document has 0 characters."
        );
    }

    #[test]
    fn consecutive_pages_cover_the_document_without_gaps_or_multibyte_splits() {
        let content = "привет мир ".repeat(3000);
        let total = content.chars().count();
        let (mut cursor, mut pages) = (0, 0);
        let mut glued = String::new();

        while cursor < total {
            let page = paginate(&content, Some(cursor));
            let page = body(&page);
            assert!(page.chars().count() <= TOOL_OUTPUT_LIMIT, "page {pages}");
            glued.push_str(page);
            cursor += page.chars().count();
            pages += 1;
        }

        assert_eq!(glued, content, "the pages do not rebuild the document");
        assert_eq!(pages, total.div_ceil(TOOL_OUTPUT_LIMIT));
    }
}
