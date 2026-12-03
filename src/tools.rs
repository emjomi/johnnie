pub mod read_file;
pub mod run_bash;
pub mod spawn_agent;
pub mod web_fetch;
pub mod web_search;

use std::{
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
pub const TOOL_OUTPUT_LIMIT: usize = 16_000;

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
// reading each tool owns (`paginate` for a file, `convert_page` for a page)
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

// the one page format both readers serve
pub fn paginate(content: &str, start_index: Option<usize>) -> String {
    if content.is_empty() {
        return "The document is empty.".to_string();
    }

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
            "Content too long. Pass `start_index={end}` to continue. \
            Characters {start}-{} of {total}:\n\n{page}",
            end - 1,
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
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
    pub const ALL: [ToolName; 5] = [
        Self::ReadFile,
        Self::RunBash,
        Self::WebFetch,
        Self::WebSearch,
        Self::SpawnAgent,
    ];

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

    use super::EgressPolicy;
    use super::{
        TOOL_OUTPUT_LIMIT, ToolName, Uuid, carried_image_types, media_output, paginate, read_file,
        run_bash, spawn_agent, web_fetch, web_search, web_status_error,
    };
    use crate::test_utils::{HEIF_STUB, MP4_STUB, PNG_1PX};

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
        let facts = super::SessionFacts {
            id: Uuid::nil(),
            dir: std::path::Path::new("/tmp"),
            model: &model,
            context_size: 10_000,
            depth: 0,
            toolset: &ToolName::ALL,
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
                "Content too long. Pass `start_index={TOOL_OUTPUT_LIMIT}` to \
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
    }

    #[test]
    fn an_empty_document_is_reported_as_empty() {
        assert_eq!(paginate("", None), "The document is empty.");
        assert_eq!(paginate("", Some(10)), "The document is empty.");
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
