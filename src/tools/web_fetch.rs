use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use dom_query::Document;
use reqwest::header::{CONTENT_TYPE, USER_AGENT};
use rig::tool::{PortableTool, ToolExecutionError, ToolOutput};

use super::{
    COMMON_USER_AGENT, MAX_CONTENT_BYTES, Pagination, WEB_CLIENT, carried_image_types,
    media_output, web_error, web_status_error,
};

const WEB_FETCH_TTL: Duration = Duration::from_mins(10);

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
    /// URL to fetch.
    url: String,
    #[serde(flatten)]
    pagination: Pagination,
}

pub struct WebFetch;

// a hit re-arms the page's TTL, so paging through a page never re-fetches it
fn cached_page(url: &str) -> Option<Arc<str>> {
    WEB_FETCH_CACHE
        .lock()
        .expect("web_fetch cache lock is never poisoned")
        .get_mut(url)
        .filter(|page| page.is_fresh())
        .map(|page| {
            page.last_seen = Instant::now();
            page.content.clone()
        })
}

// how a text page is read, by the content type its server claimed
fn convert_page(content_type: &str, text: &str) -> String {
    if content_type.starts_with("text/plain") {
        text.to_string()
    } else if content_type.starts_with("application/json") {
        serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .and_then(|json| serde_json::to_string_pretty(&json).ok())
            .unwrap_or_else(|| text.to_string())
    } else {
        Document::from(text.to_string())
            .md(Some(&["script", "style", "nav", "header", "footer"]))
            .to_string()
    }
}

// the map only ever shrinks here, so every insert first sweeps the expired pages
fn cache_page(url: &str, content: String) {
    let mut pages = WEB_FETCH_CACHE
        .lock()
        .expect("web_fetch cache lock is never poisoned");
    pages.retain(|_, page| page.is_fresh());
    pages.insert(
        url.to_string(),
        CachedPage {
            content: content.into(),
            last_seen: Instant::now(),
        },
    );
}

impl PortableTool for WebFetch {
    const NAME: &'static str = "web_fetch";

    type Args = WebFetchArgs;
    type Output = ToolOutput;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        format!(
            "Fetch content from a URL. Returns text or images ({}).",
            carried_image_types()
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(WebFetchArgs))
            .expect("args schema always serializes to JSON")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        if let Some(content) = cached_page(&args.url) {
            return Ok(ToolOutput::text(args.pagination.paginate(&content)));
        }

        let mut response = match WEB_CLIENT
            .get(&args.url)
            .header(USER_AGENT, COMMON_USER_AGENT)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => return Err(web_error(err)),
        };
        let status = response.status();

        if !status.is_success() {
            return Err(web_status_error(status));
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        // no body may outgrow the shared limit — a declared length is refused
        // before it is downloaded, a chunked one dropped the moment it streams
        // past the cap
        if let Some(len) = response
            .content_length()
            .filter(|len| *len > MAX_CONTENT_BYTES)
        {
            return Ok(ToolOutput::text(format!(
                "The page is {len} bytes, over the {MAX_CONTENT_BYTES}-byte fetch limit."
            )));
        }
        let mut body = Vec::new();
        loop {
            let Some(chunk) = response.chunk().await.map_err(web_error)? else {
                break;
            };
            body.extend_from_slice(&chunk);
            if body.len() as u64 > MAX_CONTENT_BYTES {
                return Ok(ToolOutput::text(format!(
                    "The page grew past the {MAX_CONTENT_BYTES}-byte fetch limit while downloading."
                )));
            }
        }

        // the bytes' sniff outranks the claimed content type, and a sniffed
        // image reaches the model whole — never paged, so never cached
        if let Some(media) = media_output(&body) {
            return Ok(media);
        }
        let Ok(text) = std::str::from_utf8(&body) else {
            return Ok(ToolOutput::text(
                "This undecodable binary file cannot be shown.",
            ));
        };
        let content = convert_page(&content_type, text);
        let page = args.pagination.paginate(&content);
        cache_page(&args.url, content);
        Ok(ToolOutput::text(page))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::time::{Duration, Instant};

    use rig::tool::PortableTool;

    use super::{
        CachedPage, Pagination, WEB_FETCH_CACHE, WEB_FETCH_TTL, WebFetch, WebFetchArgs, cache_page,
        cached_page, convert_page,
    };

    #[test]
    fn a_plain_page_is_its_own_markdown() {
        assert_eq!(
            convert_page("text/plain; charset=utf-8", "plain  text"),
            "plain  text"
        );
    }

    #[test]
    fn a_json_page_comes_back_pretty_printed() {
        assert_eq!(
            convert_page("application/json", r#"{"a":1,"b":[2,3]}"#),
            "{\n  \"a\": 1,\n  \"b\": [\n    2,\n    3\n  ]\n}"
        );
    }

    #[test]
    fn an_unparsable_json_page_comes_back_as_it_was() {
        assert_eq!(convert_page("application/json", "{oops"), "{oops");
    }

    #[test]
    fn an_html_page_becomes_markdown() {
        let page = convert_page(
            "text/html; charset=utf-8",
            "<h1>Title</h1><p>Body <strong>bold</strong></p><script>evil()</script>",
        );
        assert!(
            page.contains("Title") && page.contains("Body") && page.contains("bold"),
            "{page}"
        );
        assert!(!page.contains('<') && !page.contains("evil"), "{page}");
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
            "http://expired".to_string(),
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

    #[tokio::test]
    async fn cached_pages_are_paged_by_chars() {
        cache_page("http://paged", "abcdef".into());
        let page = WebFetch
            .call(WebFetchArgs {
                url: "http://paged".into(),
                pagination: Pagination {
                    start: NonZeroUsize::new(2),
                    limit: NonZeroUsize::new(3),
                },
            })
            .await
            .unwrap();
        assert_eq!(
            page.as_text(),
            Some("Showing characters 2-4 of 6. Pass `start=5` to continue:\n\nbcd")
        );
    }
}
