use std::{
    io,
    path::{Path, PathBuf},
};

use rig::tool::{PortableTool, ToolExecutionError, ToolOutput};

use super::{Content, MAX_CONTENT_BYTES, Pagination, SANDBOX_WORKSPACE, carried_image_types};
use johnnie::home;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ReadFileArgs {
    /// Path to the file to read.
    path: String,
    #[serde(flatten)]
    pagination: Pagination,
}

pub struct ReadFile {
    workspace: PathBuf,
}

impl ReadFile {
    pub fn new(workspace: PathBuf) -> Self {
        Self { workspace }
    }

    // `~` is the user's home, `SANDBOX_WORKSPACE` and relative paths the session
    // workspace; `strip_prefix` matches whole components, so `~user/x` joins the
    // workspace as a plain relative path rather than expanding to the home
    fn resolve(&self, path: &str) -> io::Result<PathBuf> {
        let path = Path::new(path);
        if let Ok(rest) = path.strip_prefix("~") {
            return Ok(home()?.join(rest));
        }
        if let Ok(rest) = path.strip_prefix(SANDBOX_WORKSPACE) {
            return Ok(self.workspace.join(rest));
        }
        if path.is_relative() {
            return Ok(self.workspace.join(path));
        }
        Ok(path.to_path_buf())
    }
}

impl PortableTool for ReadFile {
    const NAME: &'static str = "read_file";

    type Args = ReadFileArgs;
    type Output = ToolOutput;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        format!(
            "Read the contents of a file. Returns text, images ({}), or rendered PDF pages. \
            `~` is the user's home, while `{SANDBOX_WORKSPACE}` and relative paths map to the session's persistent workspace.",
            carried_image_types()
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(ReadFileArgs))
            .expect("args schema always serializes to JSON")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let path = self
            .resolve(&args.path)
            .map_err(ToolExecutionError::from_error)?;
        // metadata first — a `read` would block forever on a FIFO and never
        // reach EOF on a device like /dev/zero
        match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.is_file() => {
                if meta.len() > MAX_CONTENT_BYTES {
                    return Ok(ToolOutput::text(format!(
                        "{} is {} bytes, over the {}-byte read limit.",
                        args.path,
                        meta.len(),
                        MAX_CONTENT_BYTES
                    )));
                }
            }
            Ok(meta) if meta.is_dir() => {
                return Err(ToolExecutionError::invalid_args(format!(
                    "{} is a directory, not a file.",
                    args.path
                )));
            }
            Ok(_) => {
                return Err(ToolExecutionError::invalid_args(format!(
                    "{} is not a regular file.",
                    args.path
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(ToolExecutionError::not_found(format!(
                    "{} not found.",
                    args.path
                )));
            }
            Err(err) => return Err(ToolExecutionError::from_error(err)),
        }
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(ToolExecutionError::from_error)?;

        let content = Content::parse(bytes).await;
        Ok(args.pagination.paginate(&content).await)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use super::{ReadFile, ReadFileArgs};
    use crate::test_utils::{MP4_STUB, PDF_2PAGES, PNG_1PX, TestDir};
    use crate::tools::{MAX_CONTENT_BYTES, Pagination, SANDBOX_WORKSPACE};
    use johnnie::home;
    use rig::{
        message::{DocumentSourceKind, ImageMediaType, ToolResultContent},
        tool::{PortableTool, ToolErrorKind, ToolExecutionError, ToolOutput},
    };

    // files are asked for through the `SANDBOX_WORKSPACE` view, so every
    // `call` here also exercises the mapping
    fn fixture(slug: &str, bytes: &[u8]) -> (TestDir, ReadFile, String) {
        let dir = TestDir::new(&format!("read_file-{slug}"));
        std::fs::write(dir.path().join(slug), bytes).unwrap();
        let tool = ReadFile::new(dir.path().to_path_buf());
        (dir, tool, format!("{SANDBOX_WORKSPACE}/{slug}"))
    }

    fn args(path: &str) -> ReadFileArgs {
        ReadFileArgs {
            path: path.to_string(),
            pagination: Default::default(),
        }
    }

    async fn read(tool: &ReadFile, path: &str) -> ToolOutput {
        tool.call(args(path)).await.unwrap()
    }

    async fn read_err(tool: &ReadFile, path: &str) -> ToolExecutionError {
        tool.call(args(path)).await.unwrap_err()
    }

    #[tokio::test]
    async fn an_image_comes_back_as_one_image_block() {
        let (_dir, tool, path) = fixture("image.png", PNG_1PX);

        let output = read(&tool, &path).await;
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
        let (_dir, tool, path) = fixture("text.txt", b"hello world");

        assert_eq!(read(&tool, &path).await.as_text(), Some("hello world"));
    }

    #[tokio::test]
    async fn text_files_are_paged_by_chars() {
        let (_dir, tool, path) = fixture("paged.txt", b"abcdef");

        let page = tool
            .call(ReadFileArgs {
                path,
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
    async fn a_file_over_the_read_limit_is_refused_by_size_alone() {
        // written for real, one byte past the cap, so the refusal arrives without a read
        let (_dir, tool, path) = fixture("huge", &vec![b'a'; MAX_CONTENT_BYTES as usize + 1]);

        let text = read(&tool, &path).await;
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
    async fn pdf_files_are_paged_by_pages() {
        let (_dir, tool, path) = fixture("doc.pdf", PDF_2PAGES);

        let page = tool
            .call(ReadFileArgs {
                path,
                pagination: Pagination {
                    start: None,
                    limit: NonZeroUsize::new(1),
                },
            })
            .await
            .unwrap();
        assert!(matches!(
            page.as_content(),
            [ToolResultContent::Text(note), ToolResultContent::Image(image)]
                if note.text == "Showing pages 1-1 of 2. Pass `start=2` to continue:"
                    && image.media_type == Some(ImageMediaType::PNG)
        ));
    }

    #[tokio::test]
    async fn a_binary_named_file_answers_with_its_sniffed_type() {
        let (_dir, tool, path) = fixture("clip.mp4", MP4_STUB);

        let text = read(&tool, &path).await;
        let text = text.as_text().unwrap();
        assert!(text.contains("video/mp4"), "{text}");
    }

    #[tokio::test]
    async fn a_device_a_directory_and_a_missing_file_answer_as_their_error_kinds() {
        let dir = TestDir::new("read_file-errors");
        let tool = ReadFile::new(dir.path().to_path_buf());

        // a read here would never finish, so it must fail before it starts
        let device = read_err(&tool, "/dev/null").await;
        assert_eq!(device.kind(), ToolErrorKind::InvalidArgs, "{device}");
        assert!(
            device.to_string().contains("not a regular file"),
            "{device}"
        );

        // `SANDBOX_WORKSPACE` itself is the workspace — still a directory
        let directory = read_err(&tool, SANDBOX_WORKSPACE).await;
        assert_eq!(directory.kind(), ToolErrorKind::InvalidArgs, "{directory}");
        assert!(
            directory.to_string().contains("is a directory"),
            "{directory}"
        );

        let missing = read_err(&tool, &format!("{SANDBOX_WORKSPACE}/nope")).await;
        assert_eq!(missing.kind(), ToolErrorKind::NotFound, "{missing}");
        assert!(
            missing
                .to_string()
                .contains(&format!("{SANDBOX_WORKSPACE}/nope not found")),
            "{missing}"
        );
    }

    #[test]
    fn the_home_and_workspace_views_resolve_and_plain_paths_stay_plain() {
        let home = home().unwrap();
        let workspace = std::path::PathBuf::from("/test-workspace");
        let tool = ReadFile::new(workspace.clone());

        assert_eq!(tool.resolve("~").unwrap(), home);
        assert_eq!(
            tool.resolve("~/projects/x").unwrap(),
            home.join("projects/x")
        );
        // a doubled slash never lifts a path out of the home it names
        assert_eq!(
            tool.resolve("~//projects/x").unwrap(),
            home.join("projects/x")
        );
        // `SANDBOX_WORKSPACE` is the sandbox view of the session workspace
        assert_eq!(tool.resolve(SANDBOX_WORKSPACE).unwrap(), workspace);
        assert_eq!(
            tool.resolve(&format!("{SANDBOX_WORKSPACE}/tools/a.sh"))
                .unwrap(),
            workspace.join("tools/a.sh")
        );
        assert_eq!(
            tool.resolve(&format!("{SANDBOX_WORKSPACE}//tools/a.sh"))
                .unwrap(),
            workspace.join("tools/a.sh")
        );
        // a relative path starts in the workspace too, and `~user/x` is just
        // such a path, never a home reference
        assert_eq!(tool.resolve("a.sh").unwrap(), workspace.join("a.sh"));
        assert_eq!(tool.resolve("~user/x").unwrap(), workspace.join("~user/x"));
        // everything else stays a plain host path, even beside the workspace
        assert_eq!(
            tool.resolve(&format!("{SANDBOX_WORKSPACE}foo")).unwrap(),
            std::path::PathBuf::from(format!("{SANDBOX_WORKSPACE}foo"))
        );
        assert_eq!(
            tool.resolve("/etc/hosts").unwrap(),
            std::path::PathBuf::from("/etc/hosts")
        );
    }
}
