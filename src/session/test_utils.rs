use std::path::PathBuf;

use futures::StreamExt;
use rig::{
    agent::{Agent, AgentBuilder},
    message::Message,
    test_utils::{MockAddTool, MockCompletionModel, MockStreamEvent, MockTurn},
    tool::tool_definition,
};
use uuid::Uuid;

use super::{TRANSCRIPT, compactor::Compactor, recorder::Recorder};

pub const PREAMBLE: &str = "the preamble";

// a self-cleaning temp dir standing in for a session's real dir, pid-suffixed
// so parallel test runs cannot clash
pub struct TestDir(PathBuf);

impl TestDir {
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("johnnie-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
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

// an agent with the production hook pair over mock models: `calls` scripts the
// agent's model, `summaries` the compactor's; the dir drops with the fixture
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
