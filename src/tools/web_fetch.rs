use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use dom_query::Document;
use reqwest::header::{CONTENT_TYPE, USER_AGENT};
use rig::tool::{PortableTool, ToolExecutionError, ToolOutput};

use super::{
    COMMON_USER_AGENT, Content, MAX_CONTENT_BYTES, Pagination, WEB_CLIENT, carried_image_types,
    web_error, web_status_error,
};

const WEB_FETCH_TTL: Duration = Duration::from_mins(10);

static WEB_FETCH_CACHE: LazyLock<Mutex<HashMap<String, CachedPage>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct CachedPage {
    content: Arc<Content>,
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
fn cached_page(url: &str) -> Option<Arc<Content>> {
    WEB_FETCH_CACHE
        .lock()
        .expect("web_fetch cache lock is never poisoned")
        .get_mut(url)
        .filter(|page| page.is_fresh())
        .map(|page| {
            page.last_seen = Instant::now();
            Arc::clone(&page.content)
        })
}

// how a text page is read, by the content type its server claimed
fn convert_page(content_type: &str, text: String) -> String {
    if content_type.starts_with("text/plain") {
        text
    } else if content_type.starts_with("application/json") {
        serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|json| serde_json::to_string_pretty(&json).ok())
            .unwrap_or(text)
    } else {
        Document::from(text)
            .md(Some(&["script", "style", "nav", "header", "footer"]))
            .to_string()
    }
}

// the map only ever shrinks here, so every insert first sweeps the expired pages
fn cache_page(url: &str, content: Content) {
    let mut pages = WEB_FETCH_CACHE
        .lock()
        .expect("web_fetch cache lock is never poisoned");
    pages.retain(|_, page| page.is_fresh());
    pages.insert(
        url.to_string(),
        CachedPage {
            content: Arc::new(content),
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
            "Fetch content from a URL. Returns text, images ({}), or rendered PDF pages.",
            carried_image_types()
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(WebFetchArgs))
            .expect("args schema always serializes to JSON")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        if let Some(content) = cached_page(&args.url) {
            return Ok(args.pagination.paginate(&content).await);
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

        let content = match Content::parse(body).await {
            Content::Text(text) => {
                let converted =
                    tokio::task::spawn_blocking(move || convert_page(&content_type, text))
                        .await
                        .map_err(|err| {
                            ToolExecutionError::other(format!("Failed to parse page: {err}"))
                        })?;
                Content::Text(converted)
            }
            other => other,
        };
        let output = args.pagination.paginate(&content).await;
        cache_page(&args.url, content);
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::time::{Duration, Instant};

    use rig::{
        message::{DocumentSourceKind, ImageMediaType, ToolResultContent},
        tool::PortableTool,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::test_utils::{MP4_STUB, PDF_2PAGES, PNG_1PX};

    use super::{
        CachedPage, Content, Pagination, WEB_FETCH_CACHE, WEB_FETCH_TTL, WebFetch, WebFetchArgs,
        cache_page, cached_page, convert_page,
    };

    #[test]
    fn a_plain_page_is_its_own_markdown() {
        assert_eq!(
            convert_page("text/plain; charset=utf-8", "plain  text".into()),
            "plain  text"
        );
    }

    #[test]
    fn a_json_page_comes_back_pretty_printed() {
        assert_eq!(
            convert_page("application/json", r#"{"a":1,"b":[2,3]}"#.into()),
            "{\n  \"a\": 1,\n  \"b\": [\n    2,\n    3\n  ]\n}"
        );
    }

    #[test]
    fn an_unparsable_json_page_comes_back_as_it_was() {
        assert_eq!(convert_page("application/json", "{oops".into()), "{oops");
    }

    #[test]
    fn an_html_page_becomes_markdown() {
        let page = convert_page(
            "text/html; charset=utf-8",
            "<h1>Title</h1><p>Body <strong>bold</strong></p><script>evil()</script>".into(),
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
        cache_page("http://fresh", Content::Text("hello".into()));
        assert!(matches!(
            cached_page("http://fresh").as_deref(),
            Some(Content::Text(text)) if text == "hello"
        ));
        assert!(cached_page("http://never-fetched").is_none());
    }

    #[test]
    fn an_expired_page_is_a_miss_and_the_next_insert_forgets_it() {
        WEB_FETCH_CACHE.lock().unwrap().insert(
            "http://expired".to_string(),
            CachedPage {
                content: Content::Text("x".repeat(10)).into(),
                last_seen: Instant::now() - WEB_FETCH_TTL * 2,
            },
        );

        assert!(cached_page("http://expired").is_none());
        cache_page("http://swept", Content::Text("hello".into()));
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
        cache_page("http://replaced", Content::Text("first".into()));
        cache_page("http://replaced", Content::Text("second".into()));
        assert!(matches!(
            cached_page("http://replaced").as_deref(),
            Some(Content::Text(text)) if text == "second"
        ));
    }

    #[test]
    fn reading_a_fresh_page_rearms_its_ttl() {
        cache_page("http://read", Content::Text("hello".into()));
        let fetched_at = WEB_FETCH_CACHE.lock().unwrap()["http://read"].last_seen;
        std::thread::sleep(Duration::from_millis(2));
        assert!(matches!(
            cached_page("http://read").as_deref(),
            Some(Content::Text(text)) if text == "hello"
        ));

        let read_at = WEB_FETCH_CACHE.lock().unwrap()["http://read"].last_seen;
        assert!(read_at > fetched_at, "the read did not re-arm the TTL");
    }

    #[tokio::test]
    async fn cached_pages_are_paged_by_chars() {
        cache_page("http://paged", Content::Text("abcdef".into()));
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

    #[tokio::test]
    async fn cached_pdfs_are_paged_by_pages() {
        cache_page(
            "http://paged-pdf",
            Content::parse(PDF_2PAGES.to_vec()).await,
        );
        let page = WebFetch
            .call(WebFetchArgs {
                url: "http://paged-pdf".into(),
                pagination: Pagination {
                    start: NonZeroUsize::new(2),
                    limit: None,
                },
            })
            .await
            .unwrap();
        assert!(matches!(
            page.as_content(),
            [ToolResultContent::Image(image)] if image.media_type == Some(ImageMediaType::PNG)
        ));
    }

    async fn serve_once(content_type: &str, body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/item", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let content_type = content_type.to_string();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                counter.fetch_add(1, Ordering::Relaxed);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });

        (url, hits)
    }

    #[tokio::test]
    async fn web_fetch_sniffs_and_caches_binary_responses_end_to_end() {
        let (pdf_url, pdf_hits) = serve_once("text/plain", PDF_2PAGES.to_vec()).await;
        let first = WebFetch
            .call(WebFetchArgs {
                url: pdf_url.clone(),
                pagination: Pagination {
                    start: None,
                    limit: NonZeroUsize::new(1),
                },
            })
            .await
            .unwrap();
        assert!(matches!(
            first.as_content(),
            [ToolResultContent::Text(note), ToolResultContent::Image(_)]
                if note.text == "Showing pages 1-1 of 2. Pass `start=2` to continue:"
        ));
        let second = WebFetch
            .call(WebFetchArgs {
                url: pdf_url,
                pagination: Pagination {
                    start: NonZeroUsize::new(2),
                    limit: None,
                },
            })
            .await
            .unwrap();
        assert!(matches!(
            second.as_content(),
            [ToolResultContent::Image(image)] if image.media_type == Some(ImageMediaType::PNG)
        ));
        assert_eq!(pdf_hits.load(Ordering::Relaxed), 1);

        let (png_url, _) = serve_once("text/plain", PNG_1PX.to_vec()).await;
        let image = WebFetch
            .call(WebFetchArgs {
                url: png_url,
                pagination: Pagination::default(),
            })
            .await
            .unwrap();
        assert!(matches!(
            image.as_content(),
            [ToolResultContent::Image(img)]
                if img.media_type == Some(ImageMediaType::PNG)
                    && matches!(&img.data, DocumentSourceKind::Base64(data) if !data.is_empty())
        ));

        let (mp4_url, _) = serve_once("application/octet-stream", MP4_STUB.to_vec()).await;
        let note = WebFetch
            .call(WebFetchArgs {
                url: mp4_url,
                pagination: Pagination::default(),
            })
            .await
            .unwrap();
        assert_eq!(note.as_text(), Some("This video/mp4 file cannot be shown."));

        let mut huge_png = PNG_1PX.to_vec();
        huge_png.resize((super::super::content::TOOL_IMAGE_LIMIT / 4) * 3 + 3, 0);
        let (huge_url, _) = serve_once("image/png", huge_png).await;
        let warning = WebFetch
            .call(WebFetchArgs {
                url: huge_url.clone(),
                pagination: Pagination::default(),
            })
            .await
            .unwrap();
        assert!(
            warning.as_text().is_some_and(|t| t.contains("over the")),
            "{warning:?}"
        );
        assert!(matches!(
            cached_page(&huge_url).as_deref(),
            Some(Content::Unsupported(_))
        ));
    }
}
