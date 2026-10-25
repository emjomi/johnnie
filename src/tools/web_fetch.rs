use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use dom_query::Document;
use reqwest::header::{CONTENT_TYPE, USER_AGENT};
use rig::tool::PortableTool;

use super::{COMMON_USER_AGENT, TOOL_OUTPUT_LIMIT, WEB_CLIENT, web_timeout_message};

/// How long a cached page is served after it was last fetched or read.
const WEB_FETCH_TTL: Duration = Duration::from_mins(10);

/// Converted pages of the whole daemon: every session and subagent shares this
/// one cache, so a URL is fetched and converted once.
static WEB_FETCH_CACHE: LazyLock<Mutex<HashMap<String, CachedPage>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct CachedPage {
    content: Arc<str>,
    last_seen: Instant,
}

impl CachedPage {
    fn is_fresh(&self) -> bool {
        self.last_seen.elapsed() <= WEB_FETCH_TTL
    }
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WebFetchArgs {
    /// The webpage URL to fetch content from.
    url: String,
    /// Character offset to start reading from (default: 0)
    start_index: Option<usize>,
}

pub struct WebFetch;

/// The cached content of `url`; a hit re-arms its TTL, so a page read across
/// pages is never re-fetched. A poisoned map is as good as a fresh one: the
/// lock only ever guards plain map operations.
fn cached_page(url: &str) -> Option<Arc<str>> {
    WEB_FETCH_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_mut(url)
        .filter(|page| page.is_fresh())
        .map(|page| {
            page.last_seen = Instant::now();
            page.content.clone()
        })
}

/// The cache's only eviction: an insert is the only way a page enters the map,
/// so every insert first sweeps the expired pages.
fn cache_page(url: &str, content: String) {
    let mut pages = WEB_FETCH_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    pages.retain(|_, page| page.is_fresh());
    pages.insert(
        url.to_owned(),
        CachedPage {
            content: content.into(),
            last_seen: Instant::now(),
        },
    );
}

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
        if let Some(content) = cached_page(&args.url) {
            return Ok(paginate(&content, args.start_index));
        }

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

        let page = paginate(&content, args.start_index);
        cache_page(&args.url, content);
        Ok(page)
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
    use std::time::{Duration, Instant};

    use super::{
        CachedPage, TOOL_OUTPUT_LIMIT, WEB_FETCH_CACHE, WEB_FETCH_TTL, cache_page, cached_page,
        paginate,
    };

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

    // These tests share the one static map, so each works under its own url.

    #[test]
    fn a_fresh_page_is_served_from_the_cache() {
        cache_page("http://fresh", "hello".into());
        assert_eq!(cached_page("http://fresh").as_deref(), Some("hello"));
        assert_eq!(cached_page("http://never-fetched").as_deref(), None);
    }

    #[test]
    fn an_expired_page_is_a_miss_and_the_next_insert_forgets_it() {
        WEB_FETCH_CACHE.lock().unwrap().insert(
            "http://expired".to_owned(),
            CachedPage {
                content: "x".repeat(10).into(),
                last_seen: Instant::now() - WEB_FETCH_TTL * 2,
            },
        );

        assert_eq!(cached_page("http://expired").as_deref(), None);
        cache_page("http://swept", "hello".into());
        assert!(
            !WEB_FETCH_CACHE
                .lock()
                .unwrap()
                .contains_key("http://expired"),
            "the expired entry outlived the next insert"
        );
    }

    #[test]
    fn re_fetching_a_page_replaces_its_cached_copy() {
        cache_page("http://replaced", "first".into());
        cache_page("http://replaced", "second".into());
        assert_eq!(cached_page("http://replaced").as_deref(), Some("second"));
    }

    #[test]
    fn reading_a_fresh_page_rearms_its_ttl() {
        cache_page("http://read", "hello".into());
        let fetched_at = WEB_FETCH_CACHE.lock().unwrap()["http://read"].last_seen;
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(cached_page("http://read").as_deref(), Some("hello"));

        let read_at = WEB_FETCH_CACHE.lock().unwrap()["http://read"].last_seen;
        assert!(read_at > fetched_at, "the read did not re-arm the TTL");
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
