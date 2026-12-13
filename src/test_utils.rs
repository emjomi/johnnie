use std::path::PathBuf;

use futures::StreamExt;
use rig::{
    agent::{Agent, AgentBuilder},
    message::Message,
    test_utils::{MockAddTool, MockCompletionModel, MockStreamEvent, MockTurn},
    tool::tool_definition,
};
use uuid::Uuid;

use crate::session::{TRANSCRIPT, compactor::Compactor, recorder::Recorder};
use crate::tools::ToolName;

pub const PREAMBLE: &str = "the preamble";

pub fn all_tools() -> Vec<ToolName> {
    vec![
        ToolName::ReadFile,
        ToolName::RunBash,
        ToolName::WebFetch,
        ToolName::WebSearch,
        ToolName::SpawnAgent,
    ]
}

// a fixture dir removed on drop and re-made on creation, pid-suffixed so
// concurrent test runs cannot clash
pub struct TestDir(PathBuf);

impl TestDir {
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("johnnie-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        Self(dir)
    }

    pub fn path(&self) -> &std::path::Path {
        &self.0
    }

    pub fn transcript(&self) -> PathBuf {
        self.0.join(TRANSCRIPT)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// a 1x1 lossless PNG, the smallest real image `read_file`/`web_fetch` can sniff
pub const PNG_1PX: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0xf5, 0x69, 0x0d, 0x0a, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', b'\xae', b'4', b'2',
    b'6',
];

// the smallest input `infer` types as mp4 (ftyp isom) — a faithful magic-byte
// stub, far too short for any real player
pub const MP4_STUB: &[u8] = b"\0\0\0\x18ftypisom";

// a 16-byte ftyp box with the heic brand — an image `infer` sniffs, which the
// endpoint cannot render
pub const HEIF_STUB: &[u8] = b"\0\0\0\x10ftypheic\0\0\0\0";

// a minimal valid 2-page PDF with empty pages (pure ASCII, zero external fonts)
pub const PDF_2PAGES: &[u8] = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >> endobj\n\
xref\n\
0 5\n\
0000000000 65535 f \n\
0000000009 00000 n \n\
0000000058 00000 n \n\
0000000123 00000 n \n\
0000000194 00000 n \n\
trailer << /Size 5 /Root 1 0 R >>\n\
startxref\n\
265\n\
%%EOF\n";

// an agent with the production hook pair over mock models — `calls` scripts
// the agent's model, `summaries` the compactor's
pub struct TestAgent {
    pub dir: TestDir,
    pub agent: Agent,
    pub calls: MockCompletionModel,
    pub summaries: MockCompletionModel,
    pub recorder: Recorder,
}

impl TestAgent {
    pub fn new(
        name: &str,
        context_size: u64,
        calls: impl IntoIterator<Item = impl IntoIterator<Item = MockStreamEvent>>,
        summaries: impl IntoIterator<Item = MockTurn>,
    ) -> Self {
        let dir = TestDir::new(name);
        let agent_model = MockCompletionModel::from_stream_turns(calls);
        let summary_model = MockCompletionModel::from_turns(summaries);
        let recorder = Recorder::new(dir.transcript(), Uuid::nil(), None);
        let compactor = Compactor::new(
            summary_model.clone().erase(),
            context_size,
            PREAMBLE,
            vec![tool_definition(&MockAddTool)],
            recorder.clone(),
        );
        let agent = AgentBuilder::new(agent_model.clone().erase())
            .preamble(PREAMBLE)
            .tool(MockAddTool)
            .default_max_turns(4)
            .add_hook(compactor)
            .add_hook(recorder.clone())
            .build();
        Self {
            dir,
            agent,
            calls: agent_model,
            summaries: summary_model,
            recorder,
        }
    }

    pub async fn drive(&self, prompt: &str, history: Vec<Message>) {
        let mut stream = self.agent.prompt(prompt).history(history).stream();
        while let Some(item) = stream.next().await {
            assert!(item.is_ok(), "the run failed: {item:?}");
        }
    }
}
