use std::{num::NonZeroUsize, sync::Arc};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hayro::{
    PixmapSettings, RenderCache, RenderSettings,
    hayro_interpret::InterpreterSettings,
    hayro_syntax::{LoadPdfError, Pdf, page::Page},
    vello_cpu::color::palette::css::WHITE,
};
use rig::{
    message::{ImageMediaType, MimeType, ToolResultContent},
    tool::ToolOutput,
};

pub const TOOL_TEXT_LIMIT: usize = 32 * 1024;
pub const TOOL_IMAGE_LIMIT: usize = 4 * 1024 * 1024;

// Render at 144 DPI (2x PDF points) while capping page dimensions before
// `vello_cpu` allocates a `u16`-sized buffer, so huge MediaBoxes scale down
// instead of saturating `u16` or OOMing
const PDF_RENDER_SCALE: f32 = 2.0;
const PDF_MAX_SIDE_PX: f32 = 4096.0;

// both readers load a whole file or body before `Content::parse` sniffs it,
// so anything larger is refused by size alone (images sent to the model are
// further capped at `TOOL_IMAGE_LIMIT` while text and PDFs are paginated)
pub const MAX_CONTENT_BYTES: u64 = 16 * 1024 * 1024;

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
// the model reads can never drift from what `Content::parse` carries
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

pub enum Content {
    Text(String),
    Image {
        data: Vec<u8>,
        media_type: ImageMediaType,
    },
    Pdf(Arc<Pdf>),
    Unsupported(String),
}

fn has_disallowed_control(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | 0x0c | b'\r' | 0x1b))
}

fn decode_text(mut bytes: Vec<u8>) -> Option<String> {
    let (encoding, offset) = match encoding_rs::Encoding::for_bom(&bytes) {
        // A bare UTF-16 BOM without payload (e.g. [0xff, 0xfe]) is treated as binary.
        Some((enc, bom_len)) if bom_len == bytes.len() && enc != encoding_rs::UTF_8 => {
            return None;
        }
        Some((enc, bom_len)) => (enc, bom_len),
        None => {
            bytes = match String::from_utf8(bytes) {
                Ok(text) => return (!text.as_bytes().contains(&0)).then_some(text),
                Err(err) => err.into_bytes(),
            };
            if has_disallowed_control(&bytes) {
                return None;
            }
            let mut detector = chardetng::EncodingDetector::new();
            detector.feed(&bytes, true);
            (detector.guess(None, false), 0)
        }
    };

    let text = encoding.decode_without_bom_handling_and_without_replacement(&bytes[offset..])?;
    let is_binary = if encoding == encoding_rs::UTF_8 {
        text.as_bytes().contains(&0)
    } else {
        has_disallowed_control(text.as_bytes())
    };
    (!is_binary).then(|| text.into_owned())
}

impl Content {
    // the one parser both readers run — magic-byte media sniffing outranks any
    // UTF-8 guess
    pub async fn parse(bytes: Vec<u8>) -> Self {
        if let Some(mime) = infer::get(&bytes)
            .filter(|kind| kind.matcher_type() != infer::MatcherType::Text)
            .map(|kind| kind.mime_type())
        {
            if mime == "application/pdf" {
                return tokio::task::spawn_blocking(move || match Pdf::new(bytes) {
                    Ok(pdf) => Self::Pdf(Arc::new(pdf)),
                    Err(LoadPdfError::Decryption(_)) => {
                        Self::Unsupported("This encrypted PDF file cannot be shown.".to_string())
                    }
                    Err(LoadPdfError::Invalid) => {
                        Self::Unsupported("This invalid PDF file cannot be shown.".to_string())
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    Self::Unsupported("Failed to parse the PDF file.".to_string())
                });
            }
            return match ImageMediaType::from_mime_type(mime) {
                Some(media_type) if CARRIED_IMAGE_TYPES.contains(&media_type) => {
                    let encoded_len = base64::encoded_len(bytes.len(), true).unwrap_or(usize::MAX);
                    if encoded_len > TOOL_IMAGE_LIMIT {
                        Self::Unsupported(format!(
                            "The image is {encoded_len} bytes (base64), over the {TOOL_IMAGE_LIMIT}-byte image limit."
                        ))
                    } else {
                        Self::Image {
                            data: bytes,
                            media_type,
                        }
                    }
                }
                _ => Self::Unsupported(format!("This {mime} file cannot be shown.")),
            };
        }

        match tokio::task::spawn_blocking(move || decode_text(bytes)).await {
            Ok(Some(text)) => Self::Text(text),
            Ok(None) => {
                Self::Unsupported("This undecodable binary file cannot be shown.".to_string())
            }
            Err(_) => Self::Unsupported("Failed to decode the text file.".to_string()),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, serde::Deserialize, schemars::JsonSchema)]
pub struct Pagination {
    /// 1-based start character (text) or page (PDF). Defaults to 1.
    pub start: Option<NonZeroUsize>,
    /// Maximum characters (text) or pages (PDF) to return. Defaults to the per-call limit.
    pub limit: Option<NonZeroUsize>,
}

fn render_pdf_page<'a>(
    page: &'a Page<'a>,
    page_num: usize,
    cache: &RenderCache<'a>,
    interpreter_settings: &InterpreterSettings,
    render_settings: &RenderSettings,
) -> Result<String, String> {
    let (w, h) = page.render_dimensions();
    let scale = (PDF_MAX_SIDE_PX / w.max(h)).min(PDF_RENDER_SCALE);
    if !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 && w.min(h) * scale >= 1.0) {
        return Err(format!("PDF page {page_num} has invalid dimensions."));
    }
    let pixmap = hayro::render(
        page,
        cache,
        interpreter_settings,
        render_settings,
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );
    let png = pixmap
        .into_png()
        .map_err(|err| format!("Failed to encode PDF page {page_num}: {err}."))?;
    Ok(STANDARD.encode(&png))
}

fn continue_hint(page: usize, total: usize) -> String {
    if page < total {
        format!(" Pass `start={}` to continue.", page + 1)
    } else {
        String::new()
    }
}

fn render_pdf_pages(pdf: &Pdf, first: usize, max_pages: NonZeroUsize) -> ToolOutput {
    let cache = RenderCache::new();
    let interpreter_settings = InterpreterSettings::default();
    let render_settings = RenderSettings::default();
    let all_pages = pdf.pages();
    let total = all_pages.len();

    let mut images = Vec::new();
    let mut used_bytes = 0usize;
    let mut stop_error = None;

    for (offset, page) in all_pages[first - 1..first - 1 + max_pages.get()]
        .iter()
        .enumerate()
    {
        let encoded = match render_pdf_page(
            page,
            first + offset,
            &cache,
            &interpreter_settings,
            &render_settings,
        ) {
            Ok(encoded) => encoded,
            Err(err) => {
                if images.is_empty() {
                    let hint = continue_hint(first, total);
                    return ToolOutput::text(format!("{err}{hint}"));
                }
                stop_error = Some(err);
                break;
            }
        };
        let next_bytes = used_bytes.saturating_add(encoded.len());
        if next_bytes > TOOL_IMAGE_LIMIT {
            if images.is_empty() {
                let hint = continue_hint(first, total);
                return ToolOutput::text(format!(
                    "Page {first} of {total} is {} bytes (base64), over the {TOOL_IMAGE_LIMIT}-byte image limit.{hint}",
                    encoded.len(),
                ));
            }
            break;
        }
        used_bytes = next_bytes;
        images.push(ToolResultContent::image_base64(
            encoded,
            Some(ImageMediaType::PNG),
            None,
        ));
    }

    debug_assert!(!images.is_empty());
    let last = first + images.len() - 1;

    let mut blocks = Vec::with_capacity(images.len() + 1);
    let next = last + 1 + usize::from(stop_error.is_some());
    if stop_error.is_some() || last < total {
        let mut note = format!("Showing pages {first}-{last} of {total}.");
        if let Some(err) = stop_error {
            note.push(' ');
            note.push_str(&err);
        }
        if next <= total {
            note.push_str(&format!(" Pass `start={next}` to continue:"));
        }
        blocks.push(ToolResultContent::text(note));
    }
    blocks.extend(images);
    ToolOutput::content(blocks).expect("images is non-empty")
}

impl Pagination {
    pub async fn paginate(self, content: &Content) -> ToolOutput {
        match content {
            Content::Text(text) => ToolOutput::text(self.paginate_text(text)),
            Content::Image { data, media_type } => {
                ToolOutput::one(ToolResultContent::image_base64(
                    STANDARD.encode(data),
                    Some(media_type.clone()),
                    None,
                ))
            }
            Content::Pdf(pdf) => self.paginate_pdf(Arc::clone(pdf)).await,
            Content::Unsupported(note) => ToolOutput::text(note),
        }
    }

    async fn paginate_pdf(self, pdf: Arc<Pdf>) -> ToolOutput {
        let total = pdf.pages().len();
        if total == 0 {
            return ToolOutput::text("The document is empty.");
        }

        let first = self.start.map_or(1, NonZeroUsize::get);
        if first > total {
            let noun = if total == 1 { "page" } else { "pages" };
            return ToolOutput::text(format!(
                "Nothing to read at start {first}, as the document has {total} {noun}."
            ));
        }

        let remaining = NonZeroUsize::new(total - first + 1).expect("first <= total");
        let max_pages = self.limit.map_or(remaining, |n| n.min(remaining));

        tokio::task::spawn_blocking(move || render_pdf_pages(&pdf, first, max_pages))
            .await
            .unwrap_or_else(|_| ToolOutput::text("Failed to render the PDF page."))
    }

    // the one page format both readers serve
    fn paginate_text(self, content: &str) -> String {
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
            .map_or(TOOL_TEXT_LIMIT, |n| n.get().min(TOOL_TEXT_LIMIT));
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

#[cfg(test)]
mod tests {
    use std::{num::NonZeroUsize, sync::Arc};

    use hayro::hayro_syntax::Pdf;
    use rig::message::{DocumentSourceKind, ImageMediaType, ToolResultContent};

    use super::{Content, Pagination, TOOL_IMAGE_LIMIT, TOOL_TEXT_LIMIT, carried_image_types};
    use crate::test_utils::{HEIF_STUB, MP4_STUB, PDF_2PAGES, PNG_1PX};

    fn page(start: Option<usize>, limit: Option<usize>) -> Pagination {
        Pagination {
            start: start.map(|n| NonZeroUsize::new(n).unwrap()),
            limit: limit.map(|n| NonZeroUsize::new(n).unwrap()),
        }
    }

    async fn paginate_text(pagination: Pagination, content: &str) -> String {
        pagination
            .paginate(&Content::Text(content.into()))
            .await
            .as_text()
            .unwrap()
            .to_string()
    }

    #[test]
    fn the_description_spells_the_carried_image_types_exactly() {
        assert_eq!(carried_image_types(), "JPEG, PNG, GIF, WEBP");
    }

    #[tokio::test]
    async fn content_parse_carries_the_image_it_can_and_names_the_rest() {
        assert!(matches!(
            Content::parse(b"plain text".to_vec()).await,
            Content::Text(text) if text == "plain text"
        ));
        assert!(matches!(
            Content::parse(b"<html><body>hi</body></html>".to_vec()).await,
            Content::Text(text) if text == "<html><body>hi</body></html>"
        ));
        let image = Pagination::default()
            .paginate(&Content::parse(PNG_1PX.to_vec()).await)
            .await;
        assert!(
            matches!(image.as_content(), [ToolResultContent::Image(image)]
                if image.media_type == Some(ImageMediaType::PNG)
                    && matches!(&image.data, DocumentSourceKind::Base64(data) if !data.is_empty())),
            "{image:?}"
        );
        for (bytes, mime) in [(MP4_STUB, "video/mp4"), (HEIF_STUB, "image/heif")] {
            let note = Pagination::default()
                .paginate(&Content::parse(bytes.to_vec()).await)
                .await;
            assert_eq!(
                note.as_text(),
                Some(format!("This {mime} file cannot be shown.").as_str())
            );
        }
        let invalid_pdf = Pagination::default()
            .paginate(&Content::parse(b"%PDF-1.4\nbroken".to_vec()).await)
            .await;
        assert_eq!(
            invalid_pdf.as_text(),
            Some("This invalid PDF file cannot be shown.")
        );
        let encrypted_pdf = Pagination::default()
            .paginate(
                &Content::parse(
                    b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [] /Count 0 >> endobj\n\
xref\n0 3\n\
0000000000 65535 f \n\
0000000009 00000 n \n\
0000000058 00000 n \n\
trailer << /Size 3 /Root 1 0 R /Encrypt << /Filter /Custom >> >>\n\
startxref\n109\n%%EOF\n"
                        .to_vec(),
                )
                .await,
            )
            .await;
        assert_eq!(
            encrypted_pdf.as_text(),
            Some("This encrypted PDF file cannot be shown.")
        );
        let invalid_utf8 = Pagination::default()
            .paginate(&Content::parse(vec![0xff, 0xfe]).await)
            .await;
        assert_eq!(
            invalid_utf8.as_text(),
            Some("This undecodable binary file cannot be shown.")
        );
    }

    #[tokio::test]
    async fn content_parse_decodes_legacy_encodings() {
        let content_kind = |content: &Content| match content {
            Content::Text(text) => format!("Text({text:?})"),
            Content::Unsupported(msg) => format!("Unsupported({msg:?})"),
            Content::Image { media_type, .. } => format!("Image({media_type:?})"),
            Content::Pdf(_) => "Pdf(..)".to_string(),
        };

        let valid_cases: &[(&[u8], &str)] = &[
            // Full sentence so chardetng can distinguish Windows-1251 from other Cyrillic encodings
            (
                b"\xcf\xf0\xe8\xe2\xe5\xf2, \xec\xe8\xf0! \xdd\xf2\xee \xf2\xe5\xea\xf1\xf2 \xe2 Windows-1251.",
                "Привет, мир! Это текст в Windows-1251.",
            ),
            (&[0xff, 0xfe, b'h', 0x00, b'i', 0x00], "hi"),
            (&[0xfe, 0xff, 0x00, b'h', 0x00, b'i'], "hi"),
            (&[0xef, 0xbb, 0xbf], ""),
            (&[0xef, 0xbb, 0xbf, b'h', b'i'], "hi"),
            (b"a\x07b\x08c\x0bd", "a\x07b\x08c\x0bd"),
            (&[0xef, 0xbb, 0xbf, b'a', 0x07, b'b', 0x08, b'c', 0x0b], "a\x07b\x08c\x0b"),
        ];
        for &(bytes, expected) in valid_cases {
            let parsed = Content::parse(bytes.to_vec()).await;
            let Content::Text(text) = parsed else {
                panic!(
                    "input {bytes:?}: expected Text({expected:?}), got {}",
                    content_kind(&parsed)
                );
            };
            assert_eq!(text, expected, "input {bytes:?}");
        }

        let binary_cases: &[&[u8]] = &[
            &[0xff, 0xfe, b'a'],
            &[0xfe, 0xff, b'a'],
            &[0xef, 0xbb, 0xbf, 0x00],
            &[0xff, 0xfe, 0x00, 0x00],
            &[0xff, 0xfe, 0x01, 0x00, 0x02, 0x00],
            &[0x80, 0x00, 0x81, 0x82],
            b"abc\0def",
        ];
        for &bytes in binary_cases {
            let parsed = Content::parse(bytes.to_vec()).await;
            let Content::Unsupported(msg) = parsed else {
                panic!(
                    "input {bytes:?}: expected Unsupported(..), got {}",
                    content_kind(&parsed)
                );
            };
            assert_eq!(
                msg, "This undecodable binary file cannot be shown.",
                "input {bytes:?}"
            );
        }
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
    fn pagination_rejects_zero_start_and_limit() {
        for field in ["start", "limit"] {
            let err =
                serde_json::from_value::<Pagination>(serde_json::json!({ field: 0 })).unwrap_err();
            assert!(err.is_data(), "{field}: {err}");
        }
    }

    #[tokio::test]
    async fn pagination_caps_limit_at_tool_text_limit() {
        let content = doc(TOOL_TEXT_LIMIT + 10);
        let first = paginate_text(page(None, Some(TOOL_TEXT_LIMIT + 5)), &content).await;
        assert_eq!(body(&first).chars().count(), TOOL_TEXT_LIMIT);
        assert!(
            first.starts_with(&format!(
                "Showing characters 1-{TOOL_TEXT_LIMIT} of {}. Pass `start={}` to continue:",
                TOOL_TEXT_LIMIT + 10,
                TOOL_TEXT_LIMIT + 1
            )),
            "{first}"
        );
    }

    #[tokio::test]
    async fn content_up_to_the_limit_comes_back_untouched() {
        let content = doc(TOOL_TEXT_LIMIT);
        assert_eq!(
            paginate_text(Pagination::default(), &content).await,
            content
        );
    }

    #[tokio::test]
    async fn a_cut_page_points_at_the_next_start() {
        let content = doc(TOOL_TEXT_LIMIT * 3);
        let first = paginate_text(page(Some(1), None), &content).await;
        assert_eq!(body(&first).chars().count(), TOOL_TEXT_LIMIT);
        assert!(
            first.starts_with(&format!(
                "Showing characters 1-{TOOL_TEXT_LIMIT} of {}. Pass `start={}` to continue:",
                TOOL_TEXT_LIMIT * 3,
                TOOL_TEXT_LIMIT + 1
            )),
            "{first}"
        );

        let limited = paginate_text(page(Some(11), Some(25)), &content).await;
        assert_eq!(body(&limited).chars().count(), 25);
        assert!(
            limited.starts_with(&format!(
                "Showing characters 11-35 of {}. Pass `start=36` to continue:",
                TOOL_TEXT_LIMIT * 3
            )),
            "{limited}"
        );
    }

    #[tokio::test]
    async fn the_last_page_carries_no_hint() {
        let content = doc(TOOL_TEXT_LIMIT * 3 + 10);
        let last = paginate_text(page(Some(TOOL_TEXT_LIMIT * 3 + 1), None), &content).await;
        assert_eq!(last.chars().count(), 10, "the whole document came back");
        assert!(!last.contains("start="), "{last}");
    }

    #[tokio::test]
    async fn a_start_past_the_end_is_reported_as_nothing_to_read() {
        assert_eq!(
            paginate_text(page(Some(2), None), &doc(1)).await,
            "Nothing to read at start 2, as the document has 1 character."
        );
        assert_eq!(
            paginate_text(page(Some(101), None), &doc(100)).await,
            "Nothing to read at start 101, as the document has 100 characters."
        );
        assert_eq!(
            paginate_text(page(Some(500), None), &doc(100)).await,
            "Nothing to read at start 500, as the document has 100 characters."
        );
    }

    #[tokio::test]
    async fn an_empty_document_is_reported_as_empty() {
        assert_eq!(
            paginate_text(Pagination::default(), "").await,
            "The document is empty."
        );
        assert_eq!(
            paginate_text(page(Some(10), None), "").await,
            "The document is empty."
        );
    }

    #[tokio::test]
    async fn consecutive_pages_cover_the_document_without_gaps_or_multibyte_splits() {
        let content = "привет мир ".repeat(3000);
        let total = content.chars().count();
        let (mut cursor, mut pages) = (1, 0);
        let mut glued = String::new();

        while cursor <= total {
            let chunk = paginate_text(page(Some(cursor), None), &content).await;
            let chunk = body(&chunk);
            assert!(chunk.chars().count() <= TOOL_TEXT_LIMIT, "page {pages}");
            glued.push_str(chunk);
            cursor += chunk.chars().count();
            pages += 1;
        }

        assert_eq!(glued, content, "the pages do not rebuild the document");
        assert_eq!(pages, total.div_ceil(TOOL_TEXT_LIMIT));
    }

    #[tokio::test]
    async fn an_oversized_image_warns_instead_of_sending_bytes() {
        let mut huge = PNG_1PX.to_vec();
        huge.resize((TOOL_IMAGE_LIMIT / 4) * 3 + 3, 0);
        let content = Content::parse(huge).await;
        assert!(matches!(content, Content::Unsupported(_)));
        let out = Pagination::default().paginate(&content).await;
        let text = out.as_text().unwrap();
        assert!(text.contains("over the"), "{text}");
        assert!(text.contains(&format!("{TOOL_IMAGE_LIMIT}-byte")), "{text}");
    }

    #[tokio::test]
    async fn pdf_pages_paginate_by_limit() {
        let pdf = Content::parse(PDF_2PAGES.to_vec()).await;
        assert!(matches!(pdf, Content::Pdf(_)));

        let whole = Pagination::default().paginate(&pdf).await;
        assert_eq!(whole.as_content().len(), 2, "{whole:?}");
        assert!(
            whole
                .as_content()
                .iter()
                .all(|part| matches!(part, ToolResultContent::Image(_))),
            "{whole:?}"
        );

        let first = page(None, Some(1)).paginate(&pdf).await;
        assert!(matches!(
            first.as_content(),
            [ToolResultContent::Text(note), ToolResultContent::Image(_)]
                if note.text == "Showing pages 1-1 of 2. Pass `start=2` to continue:"
        ));

        let last = page(Some(2), Some(1)).paginate(&pdf).await;
        assert!(matches!(last.as_content(), [ToolResultContent::Image(_)]));

        let past_end = page(Some(3), None).paginate(&pdf).await;
        assert_eq!(
            past_end.as_text(),
            Some("Nothing to read at start 3, as the document has 2 pages.")
        );
    }

    #[tokio::test]
    async fn empty_pdf_is_reported_as_empty() {
        let empty_pdf = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [] /Count 0 >> endobj\n\
xref\n0 3\n\
0000000000 65535 f \n\
0000000009 00000 n \n\
0000000058 00000 n \n\
trailer << /Size 3 /Root 1 0 R >>\nstartxref\n109\n%%EOF\n";
        let parsed = Pdf::new(empty_pdf.to_vec()).unwrap();
        let out = Pagination::default()
            .paginate(&Content::Pdf(Arc::new(parsed)))
            .await;
        assert_eq!(out.as_text(), Some("The document is empty."));
    }

    #[tokio::test]
    async fn pdf_page_scaling_below_one_pixel_reports_invalid_dimensions_without_dropping_prior_pages()
     {
        let pdf_bytes = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 10000 1] >> endobj\n\
5 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >> endobj\n\
trailer << /Root 1 0 R >>\n%%EOF\n";
        let pdf = Content::parse(pdf_bytes.to_vec()).await;

        let out = Pagination::default().paginate(&pdf).await;
        assert!(
            matches!(
                out.as_content(),
                [ToolResultContent::Text(note), ToolResultContent::Image(_)]
                    if note.text == "Showing pages 1-1 of 3. PDF page 2 has invalid dimensions. Pass `start=3` to continue:"
            ),
            "{out:?}"
        );

        let broken_only = page(Some(2), Some(1)).paginate(&pdf).await;
        assert_eq!(
            broken_only.as_text(),
            Some("PDF page 2 has invalid dimensions. Pass `start=3` to continue.")
        );

        let broken_last = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 10000 1] >> endobj\n\
trailer << /Root 1 0 R >>\n%%EOF\n";
        let broken_last = Content::parse(broken_last.to_vec()).await;
        let out = Pagination::default().paginate(&broken_last).await;
        assert_eq!(out.as_text(), Some("PDF page 1 has invalid dimensions."));
    }

    fn noisy_rgb_pdf(side: usize, pages: usize) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(side * side * 3);
        let mut state: u32 = 0x1234_5678;
        for _ in 0..side * side * 3 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            pixels.push((state >> 24) as u8);
        }

        let mut out = Vec::from(&b"%PDF-1.4\n"[..]);
        let pt = side as f32 / super::PDF_RENDER_SCALE;
        let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 4 + i * 2)).collect();
        out.extend_from_slice(
            format!(
                "1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
                 2 0 obj << /Type /Pages /Kids [{}] /Count {pages} >> endobj\n\
                 3 0 obj << /Type /XObject /Subtype /Image /Width {side} /Height {side} \
                 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n",
                kids.join(" "),
                pixels.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(&pixels);
        out.extend_from_slice(b"\nendstream\nendobj\n");

        for i in 0..pages {
            let page_id = 4 + i * 2;
            let content_id = page_id + 1;
            let content = format!("q {pt} 0 0 {pt} 0 0 cm /Im Do Q\n");
            out.extend_from_slice(
                format!(
                    "{page_id} 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 {pt} {pt}] \
                     /Resources << /XObject << /Im 3 0 R >> >> /Contents {content_id} 0 R >> endobj\n\
                     {content_id} 0 obj << /Length {} >>\nstream\n{content}endstream\nendobj\n",
                    content.len()
                )
                .as_bytes(),
            );
        }
        out.extend_from_slice(b"trailer << /Root 1 0 R >>\n%%EOF\n");
        out
    }

    #[tokio::test]
    async fn pdf_pages_stop_before_exceeding_tool_image_limit_and_warn_when_first_page_exceeds_it()
    {
        let multi = Content::parse(noisy_rgb_pdf(750, 2)).await;
        let batch = Pagination::default().paginate(&multi).await;
        assert!(
            matches!(
                batch.as_content(),
                [ToolResultContent::Text(note), ToolResultContent::Image(_)]
                    if note.text == "Showing pages 1-1 of 2. Pass `start=2` to continue:"
            ),
            "{batch:?}"
        );

        let huge = Content::parse(noisy_rgb_pdf(1040, 2)).await;
        let first_warning = Pagination::default().paginate(&huge).await;
        let text = first_warning.as_text().unwrap();
        assert!(text.starts_with("Page 1 of 2 is "), "{text}");
        assert!(
            text.contains(&format!("over the {TOOL_IMAGE_LIMIT}-byte image limit.")),
            "{text}"
        );
        assert!(text.ends_with(" Pass `start=2` to continue."), "{text}");

        let last_warning = page(Some(2), None).paginate(&huge).await;
        let text = last_warning.as_text().unwrap();
        assert!(text.starts_with("Page 2 of 2 is "), "{text}");
        assert!(
            text.ends_with(&format!("over the {TOOL_IMAGE_LIMIT}-byte image limit.")),
            "{text}"
        );
    }
}
