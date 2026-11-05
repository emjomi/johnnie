use std::{io, path::PathBuf};

use rig::tool::{PortableTool, ToolExecutionError, ToolOutput};

use super::{MAX_CONTENT_BYTES, carried_image_types, media_output, paginate};
use johnnie::home;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ReadFileArgs {
    /// Path of the file to read.
    path: String,
    /// Character offset to start reading from (default is 0).
    start_index: Option<usize>,
}

pub struct ReadFile;

// only `~` and `~/…` expand — a `~user` path stays plain
fn expand_tilde(path: &str) -> io::Result<PathBuf> {
    if path == "~" {
        home()
    } else if let Some(rest) = path.strip_prefix("~/") {
        Ok(home()?.join(rest))
    } else {
        Ok(PathBuf::from(path))
    }
}

impl PortableTool for ReadFile {
    const NAME: &'static str = "read_file";

    type Args = ReadFileArgs;
    type Output = ToolOutput;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        format!(
            "Read the contents of a file. \
            Supports text files and images ({}).",
            carried_image_types()
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(ReadFileArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let path = expand_tilde(&args.path).map_err(ToolExecutionError::from_error)?;
        // metadata first — a `read` would block forever on a FIFO and never
        // reach EOF on a device like /dev/zero
        match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.is_file() => {
                if meta.len() > MAX_CONTENT_BYTES {
                    return Ok(ToolOutput::text(format!(
                        "{} is {} bytes, over the {}-byte read limit.",
                        path.display(),
                        meta.len(),
                        MAX_CONTENT_BYTES
                    )));
                }
            }
            Ok(meta) if meta.is_dir() => {
                return Err(ToolExecutionError::invalid_args(format!(
                    "{} is a directory, not a file.",
                    path.display()
                )));
            }
            Ok(_) => {
                return Err(ToolExecutionError::invalid_args(format!(
                    "{} is not a regular file.",
                    path.display()
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(ToolExecutionError::not_found(format!(
                    "{} not found.",
                    path.display()
                )));
            }
            Err(err) => return Err(ToolExecutionError::from_error(err)),
        }
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(ToolExecutionError::from_error)?;

        // the sniff outranks any encoding guess — bytes with a media header
        // stay media even when they also decode as UTF-8
        if let Some(media) = media_output(&bytes) {
            return Ok(media);
        }
        Ok(ToolOutput::text(match String::from_utf8(bytes) {
            Ok(content) => paginate(&content, args.start_index),
            Err(_) => "This undecodable binary file cannot be shown.".to_string(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{ReadFile, ReadFileArgs, expand_tilde};
    use crate::test_utils::{MP4_STUB, PNG_1PX, TestDir};
    use crate::tools::{MAX_CONTENT_BYTES, TOOL_OUTPUT_LIMIT};
    use johnnie::home;
    use rig::{
        message::{DocumentSourceKind, ImageMediaType, ToolResultContent},
        tool::{PortableTool, ToolErrorKind, ToolExecutionError, ToolOutput},
    };

    fn fixture(slug: &str, bytes: &[u8]) -> (TestDir, std::path::PathBuf) {
        let dir = TestDir::new(&format!("read_file-{slug}"));
        let path = dir.path().join(slug);
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    fn args(path: &std::path::Path) -> ReadFileArgs {
        ReadFileArgs {
            path: path.display().to_string(),
            start_index: None,
        }
    }

    async fn read(path: &std::path::Path) -> ToolOutput {
        ReadFile.call(args(path)).await.unwrap()
    }

    async fn read_err(path: &std::path::Path) -> ToolExecutionError {
        ReadFile.call(args(path)).await.unwrap_err()
    }

    #[tokio::test]
    async fn an_image_comes_back_as_one_image_block() {
        let (_dir, path) = fixture("image.png", PNG_1PX);

        let output = read(&path).await;
        let content = output.as_content();
        assert_eq!(content.len(), 1, "{content:?}");
        assert!(
            matches!(&content[0], ToolResultContent::Image(image)
                if image.media_type == Some(ImageMediaType::PNG)
                    && matches!(&image.data, DocumentSourceKind::Base64(data) if !data.is_empty())),
            "{:?}",
            content[0]
        );
    }

    #[tokio::test]
    async fn text_comes_back_as_one_untouched_page() {
        let (_dir, path) = fixture("text.txt", b"hello world");

        assert_eq!(read(&path).await.as_text(), Some("hello world"));
    }

    #[tokio::test]
    async fn a_long_text_file_pages_through_paginate() {
        let (_dir, path) = fixture("long.txt", "a".repeat(TOOL_OUTPUT_LIMIT + 10).as_bytes());

        let text = read(&path).await;
        assert!(
            text.as_text()
                .unwrap()
                .starts_with("Content too long. Pass `start_index="),
            "{}",
            &text.as_text().unwrap()[..60]
        );
    }

    #[tokio::test]
    async fn a_file_over_the_read_limit_is_refused_by_size_alone() {
        // written for real, one byte past the cap, so the refusal arrives without a read
        let (_dir, path) = fixture("huge", &vec![b'a'; MAX_CONTENT_BYTES as usize + 1]);

        let text = read(&path).await;
        let text = text.as_text().unwrap();
        assert!(
            text.contains(&format!(
                "{} bytes, over the {}-byte read limit",
                MAX_CONTENT_BYTES + 1,
                MAX_CONTENT_BYTES
            )),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_binary_named_file_answers_with_its_sniffed_type() {
        let (_dir, path) = fixture("clip.mp4", MP4_STUB);

        let text = read(&path).await;
        let text = text.as_text().unwrap();
        assert!(text.contains("video/mp4"), "{text}");
    }

    #[tokio::test]
    async fn a_device_a_directory_and_a_missing_file_answer_as_their_error_kinds() {
        // a read here would never finish, so it must fail before it starts
        let device = read_err(std::path::Path::new("/dev/null")).await;
        assert_eq!(device.kind(), ToolErrorKind::InvalidArgs, "{device}");
        assert!(
            device.to_string().contains("not a regular file"),
            "{device}"
        );

        let directory = read_err(std::path::Path::new(&std::env::temp_dir())).await;
        assert_eq!(directory.kind(), ToolErrorKind::InvalidArgs, "{directory}");
        assert!(
            directory.to_string().contains("is a directory"),
            "{directory}"
        );

        let missing = read_err(std::path::Path::new("/nonexistent-johnnie-read_file/nope")).await;
        assert_eq!(missing.kind(), ToolErrorKind::NotFound, "{missing}");
        assert!(missing.to_string().contains("not found"), "{missing}");
    }

    #[tokio::test]
    async fn tilde_expands_to_the_users_home() {
        let home = home().unwrap();
        assert_eq!(
            expand_tilde("~/projects/x").unwrap(),
            home.join("projects/x")
        );
        assert_eq!(expand_tilde("~").unwrap(), home);
        assert_eq!(
            expand_tilde("/tmp/x").unwrap(),
            std::path::PathBuf::from("/tmp/x")
        );
        assert_eq!(
            expand_tilde("~user/x").unwrap(),
            std::path::PathBuf::from("~user/x")
        );
    }
}
