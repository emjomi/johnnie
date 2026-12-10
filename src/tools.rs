pub mod read_file;
pub mod run_bash;
pub mod spawn_agent;
pub mod web_fetch;
pub mod web_search;

use std::{
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rig::{
    DynModel,
    message::{ImageMediaType, MimeType, ToolResultContent},
    operation::Completion,
    tool::{PortableTool, ToolErrorKind, ToolExecutionError, ToolOutput, server::ToolServer},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) use run_bash::EgressPolicy;

pub const COMMON_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
pub const TOOL_OUTPUT_LIMIT: usize = 32 * 1024;

// the path the session workspace is known by inside the sandbox —
// `run_bash` binds it there, `read_file` maps paths under it back
pub const SANDBOX_WORKSPACE: &str = "/tmp";

// both readers read a whole file or page before sniffing it, so anything
// larger is refused by size alone — a sniffed image lives on as base64 in
// every later request through the history, and a text body this large could
// never fit a page anyway
pub const MAX_CONTENT_BYTES: u64 = 16 * 1024 * 1024;

const WEB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WEB_TIMEOUT: Duration = Duration::from_secs(30);

pub static WEB_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(WEB_CONNECT_TIMEOUT)
        .timeout(WEB_TIMEOUT)
        .build()
        .expect("`WEB_CLIENT` is built from statically valid settings")
});

// the image types the endpoint renders as `image_url` — rig knows SVG and
// HEIC/HEIF too, but those shipped as data URLs fail the completion outright,
// so they stay notes like any other media
const CARRIED_IMAGE_TYPES: [ImageMediaType; 4] = [
    ImageMediaType::JPEG,
    ImageMediaType::PNG,
    ImageMediaType::GIF,
    ImageMediaType::WEBP,
];

// the allow-list spelled out for the tools' descriptions, so the image list
// the model reads can never drift from what `media_output` carries
pub fn carried_image_types() -> String {
    CARRIED_IMAGE_TYPES
        .iter()
        .map(|media| {
            let mime = media.to_mime_type();
            mime.strip_prefix("image/").unwrap_or(mime).to_uppercase()
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// the one sniff both readers run — `None` means the bytes are text, whose
// reading each tool owns (`Pagination::paginate` for a file, `convert_page` then `Pagination::paginate` for a page)
pub fn media_output(bytes: &[u8]) -> Option<ToolOutput> {
    let mime = infer::get(bytes)
        .filter(|kind| kind.matcher_type() != infer::MatcherType::Text)?
        .mime_type();
    Some(match ImageMediaType::from_mime_type(mime) {
        Some(media) if CARRIED_IMAGE_TYPES.contains(&media) => ToolOutput::one(
            ToolResultContent::image_base64(STANDARD.encode(bytes), Some(media), None),
        ),
        _ => ToolOutput::text(format!("This {mime} file cannot be shown.")),
    })
}

// both web tools' reqwest error. A connect timeout is reqwest's only error
// that is a timeout and a connect failure at once, so it is matched first and
// claims the connect deadline
pub fn web_error(err: reqwest::Error) -> ToolExecutionError {
    match err {
        err if err.is_timeout() && err.is_connect() => ToolExecutionError::timeout(format!(
            "The page did not connect within {}s.",
            WEB_CONNECT_TIMEOUT.as_secs()
        )),
        err if err.is_timeout() => ToolExecutionError::timeout(format!(
            "The page did not answer within {}s.",
            WEB_TIMEOUT.as_secs()
        )),
        err if err.is_connect() => ToolExecutionError::network("The page could not be reached."),
        err => ToolExecutionError::from_error(err),
    }
}

pub fn web_status_error(status: reqwest::StatusCode) -> ToolExecutionError {
    let kind = match status {
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            ToolErrorKind::PermissionDenied
        }
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE => ToolErrorKind::NotFound,
        reqwest::StatusCode::TOO_MANY_REQUESTS => ToolErrorKind::RateLimited,
        _ if status.is_server_error() => ToolErrorKind::Provider,
        _ => ToolErrorKind::Other,
    };
    ToolExecutionError::new(kind, format!("Request failed: {status}"))
}

#[derive(Debug, Default, Clone, Copy, serde::Deserialize, schemars::JsonSchema)]
pub struct Pagination {
    /// First character to read (defaults to 1).
    pub start: Option<NonZeroUsize>,
    /// Maximum number of characters to read.
    #[schemars(range(max = TOOL_OUTPUT_LIMIT))]
    pub limit: Option<NonZeroUsize>,
}

impl Pagination {
    // the one page format both readers serve
    pub fn paginate(self, content: &str) -> String {
        if content.is_empty() {
            return "The document is empty.".to_string();
        }

        let first = self.start.map_or(1, NonZeroUsize::get);
        let mut chars = content.char_indices();
        let mut total = 0;
        let Some((start_byte, _)) = chars.by_ref().inspect(|_| total += 1).nth(first - 1) else {
            let noun = if total == 1 {
                "character"
            } else {
                "characters"
            };
            return format!(
                "Nothing to read at start {first}, as the document has {total} {noun}."
            );
        };

        let max_chars = self
            .limit
            .map_or(TOOL_OUTPUT_LIMIT, |n| n.get().min(TOOL_OUTPUT_LIMIT));
        let Some((end_byte, _)) = chars.nth(max_chars - 1) else {
            return content[start_byte..].to_string();
        };

        let page = &content[start_byte..end_byte];
        let last = first + max_chars - 1;
        let total = last + 1 + chars.count();

        format!(
            "Showing characters {first}-{last} of {total}. Pass `start={}` to continue:\n\n{page}",
            last + 1,
        )
    }
}

pub struct SessionFacts<'a> {
    pub id: Uuid,
    pub dir: &'a Path,
    pub model: &'a DynModel<Completion>,
    pub context_size: u64,
    pub depth: usize,
    pub toolset: &'a [ToolName],
    pub allowed_hosts: &'a EgressPolicy,
}

impl SessionFacts<'_> {
    fn workspace(&self) -> PathBuf {
        self.dir.join("workspace")
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum ToolName {
    ReadFile,
    RunBash,
    WebFetch,
    WebSearch,
    SpawnAgent,
}

impl ToolName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadFile => read_file::ReadFile::NAME,
            Self::RunBash => run_bash::RunBash::NAME,
            Self::WebFetch => web_fetch::WebFetch::NAME,
            Self::WebSearch => web_search::WebSearch::NAME,
            Self::SpawnAgent => spawn_agent::SpawnAgent::NAME,
        }
    }

    pub fn register(self, server: ToolServer, facts: &SessionFacts) -> ToolServer {
        match self {
            Self::ReadFile => server.tool(read_file::ReadFile::new(facts.workspace())),
            Self::RunBash => server.tool(run_bash::RunBash::new(
                facts.workspace(),
                facts.allowed_hosts.clone(),
            )),
            Self::WebFetch => server.tool(web_fetch::WebFetch),
            Self::WebSearch => server.tool(web_search::WebSearch),
            Self::SpawnAgent => server.tool(spawn_agent::SpawnAgent::new(facts)),
        }
    }
}

#[cfg(test)]
mod tests {
    use rig::{
        message::{DocumentSourceKind, ImageMediaType, ToolResultContent},
        test_utils::{MockCompletionModel, MockStreamEvent},
        tool::{PortableTool, ToolContext, ToolErrorKind, server::ToolServer},
    };

    use std::num::NonZeroUsize;

    use super::EgressPolicy;
    use super::{
        Pagination, TOOL_OUTPUT_LIMIT, ToolName, Uuid, carried_image_types, media_output,
        read_file, run_bash, spawn_agent, web_fetch, web_search, web_status_error,
    };
    use crate::test_utils::{HEIF_STUB, MP4_STUB, PNG_1PX, all_tools};

    fn page(start: Option<usize>, limit: Option<usize>) -> Pagination {
        Pagination {
            start: start.map(|n| NonZeroUsize::new(n).unwrap()),
            limit: limit.map(|n| NonZeroUsize::new(n).unwrap()),
        }
    }

    #[test]
    fn the_description_spells_the_carried_image_types_exactly() {
        assert_eq!(carried_image_types(), "JPEG, PNG, GIF, WEBP");
    }

    #[test]
    fn media_output_carries_the_image_it_can_and_names_the_rest() {
        assert!(media_output(b"plain text").is_none());
        assert!(media_output(b"<html><body>hi</body></html>").is_none());
        let image = media_output(PNG_1PX).expect("a sniffed PNG is carried");
        assert!(
            matches!(image.as_content(), [ToolResultContent::Image(image)]
                if image.media_type == Some(ImageMediaType::PNG)
                    && matches!(&image.data, DocumentSourceKind::Base64(data) if !data.is_empty())),
            "{image:?}"
        );
        for (bytes, mime) in [(MP4_STUB, "video/mp4"), (HEIF_STUB, "image/heif")] {
            let note = media_output(bytes).expect("sniffed media is answered");
            assert_eq!(
                note.as_text(),
                Some(format!("This {mime} file cannot be shown.").as_str())
            );
        }
    }

    #[test]
    fn a_failed_status_becomes_the_error_kind_its_status_names() {
        let failed = [
            (
                reqwest::StatusCode::UNAUTHORIZED,
                ToolErrorKind::PermissionDenied,
            ),
            (
                reqwest::StatusCode::FORBIDDEN,
                ToolErrorKind::PermissionDenied,
            ),
            (reqwest::StatusCode::NOT_FOUND, ToolErrorKind::NotFound),
            (reqwest::StatusCode::GONE, ToolErrorKind::NotFound),
            (
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                ToolErrorKind::RateLimited,
            ),
            (
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                ToolErrorKind::Provider,
            ),
            (
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                ToolErrorKind::Provider,
            ),
            (reqwest::StatusCode::BAD_REQUEST, ToolErrorKind::Other),
        ];
        for (status, kind) in failed {
            let err = web_status_error(status);
            assert_eq!(err.kind(), kind, "{status}");
            assert!(err.to_string().contains("Request failed"), "{err}");
        }
    }

    #[test]
    fn tool_names_deserialize_from_the_tools_wire_names() {
        let named = [
            (ToolName::ReadFile, read_file::ReadFile::NAME),
            (ToolName::RunBash, run_bash::RunBash::NAME),
            (ToolName::WebFetch, web_fetch::WebFetch::NAME),
            (ToolName::WebSearch, web_search::WebSearch::NAME),
            (ToolName::SpawnAgent, spawn_agent::SpawnAgent::NAME),
        ];
        for (tool_name, expected) in named {
            assert_eq!(
                serde_json::from_str::<ToolName>(&format!("\"{expected}\"")).unwrap(),
                tool_name
            );
        }
        assert!(serde_json::from_str::<ToolName>("\"websearch\"").is_err());
    }

    #[tokio::test]
    async fn args_failing_the_schema_are_refused_as_invalid() {
        let model =
            MockCompletionModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new()).erase();
        let allowed_hosts = EgressPolicy::default();
        let all = all_tools();
        let facts = super::SessionFacts {
            id: Uuid::nil(),
            dir: std::path::Path::new("/tmp"),
            model: &model,
            context_size: 10_000,
            depth: 0,
            toolset: &all,
            allowed_hosts: &allowed_hosts,
        };
        let handle = ToolName::SpawnAgent
            .register(ToolServer::new(), &facts)
            .run();
        let result = handle
            .execute("spawn_agent", r#"{"tools": []}"#, &mut ToolContext::new())
            .await;
        assert!(
            result.is_error_kind(ToolErrorKind::InvalidArgs),
            "{result:?}"
        );
    }

    fn doc(chars: usize) -> String {
        (0..chars)
            .map(|i| (b'a' + (i % 26) as u8) as char)
            .collect()
    }

    fn body(page: &str) -> &str {
        page.split_once(":\n\n").map_or(page, |(_, body)| body)
    }

    #[test]
    fn pagination_flattens_into_reader_schemas() {
        let read_schema = read_file::ReadFile::new(std::path::PathBuf::new()).parameters();
        let fetch_schema = web_fetch::WebFetch.parameters();

        for (schema, required) in [(read_schema, "path"), (fetch_schema, "url")] {
            let props = schema["properties"].as_object().unwrap();
            assert!(props.contains_key(required), "{schema}");
            assert!(props.contains_key("start"), "{schema}");
            assert!(props.contains_key("limit"), "{schema}");
            assert_eq!(props["start"]["minimum"], 1, "{schema}");
            assert_eq!(props["limit"]["minimum"], 1, "{schema}");
            assert_eq!(props["limit"]["maximum"], TOOL_OUTPUT_LIMIT, "{schema}");
            assert!(!props.contains_key("pagination"), "{schema}");
            assert_eq!(schema["required"], serde_json::json!([required]));
        }
    }

    #[test]
    fn pagination_rejects_zero_start_and_limit() {
        for field in ["start", "limit"] {
            let err =
                serde_json::from_value::<Pagination>(serde_json::json!({ field: 0 })).unwrap_err();
            assert!(err.is_data(), "{field}: {err}");
        }
    }

    #[test]
    fn pagination_caps_limit_at_tool_output_limit() {
        let content = doc(TOOL_OUTPUT_LIMIT + 10);
        let first = page(None, Some(TOOL_OUTPUT_LIMIT + 5)).paginate(&content);
        assert_eq!(body(&first).chars().count(), TOOL_OUTPUT_LIMIT);
        assert!(
            first.starts_with(&format!(
                "Showing characters 1-{TOOL_OUTPUT_LIMIT} of {}. Pass `start={}` to continue:",
                TOOL_OUTPUT_LIMIT + 10,
                TOOL_OUTPUT_LIMIT + 1
            )),
            "{first}"
        );
    }

    #[test]
    fn content_up_to_the_limit_comes_back_untouched() {
        let content = doc(TOOL_OUTPUT_LIMIT);
        assert_eq!(Pagination::default().paginate(&content), content);
    }

    #[test]
    fn a_cut_page_points_at_the_next_start() {
        let content = doc(TOOL_OUTPUT_LIMIT * 3);
        let first = page(Some(1), None).paginate(&content);
        assert_eq!(body(&first).chars().count(), TOOL_OUTPUT_LIMIT);
        assert!(
            first.starts_with(&format!(
                "Showing characters 1-{TOOL_OUTPUT_LIMIT} of {}. Pass `start={}` to continue:",
                TOOL_OUTPUT_LIMIT * 3,
                TOOL_OUTPUT_LIMIT + 1
            )),
            "{first}"
        );

        let limited = page(Some(11), Some(25)).paginate(&content);
        assert_eq!(body(&limited).chars().count(), 25);
        assert!(
            limited.starts_with(&format!(
                "Showing characters 11-35 of {}. Pass `start=36` to continue:",
                TOOL_OUTPUT_LIMIT * 3
            )),
            "{limited}"
        );
    }

    #[test]
    fn the_last_page_carries_no_hint() {
        let content = doc(TOOL_OUTPUT_LIMIT * 3 + 10);
        let last = page(Some(TOOL_OUTPUT_LIMIT * 3 + 1), None).paginate(&content);
        assert_eq!(last.chars().count(), 10, "the whole document came back");
        assert!(!last.contains("start="), "{last}");
    }

    #[test]
    fn a_start_past_the_end_is_reported_as_nothing_to_read() {
        assert_eq!(
            page(Some(2), None).paginate(&doc(1)),
            "Nothing to read at start 2, as the document has 1 character."
        );
        assert_eq!(
            page(Some(101), None).paginate(&doc(100)),
            "Nothing to read at start 101, as the document has 100 characters."
        );
        assert_eq!(
            page(Some(500), None).paginate(&doc(100)),
            "Nothing to read at start 500, as the document has 100 characters."
        );
    }

    #[test]
    fn an_empty_document_is_reported_as_empty() {
        assert_eq!(Pagination::default().paginate(""), "The document is empty.");
        assert_eq!(page(Some(10), None).paginate(""), "The document is empty.");
    }

    #[test]
    fn consecutive_pages_cover_the_document_without_gaps_or_multibyte_splits() {
        let content = "привет мир ".repeat(3000);
        let total = content.chars().count();
        let (mut cursor, mut pages) = (1, 0);
        let mut glued = String::new();

        while cursor <= total {
            let chunk = page(Some(cursor), None).paginate(&content);
            let chunk = body(&chunk);
            assert!(chunk.chars().count() <= TOOL_OUTPUT_LIMIT, "page {pages}");
            glued.push_str(chunk);
            cursor += chunk.chars().count();
            pages += 1;
        }

        assert_eq!(glued, content, "the pages do not rebuild the document");
        assert_eq!(pages, total.div_ceil(TOOL_OUTPUT_LIMIT));
    }
}
