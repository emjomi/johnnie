use anyhow::Result;
use johnnie::Outgoing;

use super::Channel;

/// Headless one-turn channel: delivers the task once, captures the turn's
/// final text segment in [`Oneshot::report`]. Only tool activity starts a new
/// segment; reasoning and compaction flow over the report without resetting
/// it (reasoning can stream after its text, and is not part of it).
pub struct Oneshot {
    prompt: Option<String>,
    /// The captured report; readable once `Session::serve` hands the channel
    /// back.
    pub report: String,
}

impl Oneshot {
    pub fn new(prompt: String) -> Self {
        Self {
            prompt: Some(prompt),
            report: String::new(),
        }
    }
}

impl Channel for Oneshot {
    async fn recv(&mut self) -> Result<Option<String>> {
        Ok(self.prompt.take())
    }

    async fn send(&mut self, event: Outgoing) -> Result<()> {
        match event {
            Outgoing::Text(text) => self.report.push_str(&text),
            Outgoing::ToolCall { .. } | Outgoing::ToolResult { .. } => self.report.clear(),
            Outgoing::Reasoning(_) | Outgoing::Compacting(_) => {}
        }
        Ok(())
    }

    async fn end_turn(&mut self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn delivers_the_prompt_once() {
        let mut channel = Oneshot::new("task".into());
        assert_eq!(channel.recv().await.unwrap().as_deref(), Some("task"));
        assert!(channel.recv().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn captures_the_final_text_segment() {
        let mut channel = Oneshot::new("task".into());
        channel
            .send(Outgoing::Text("narrating".into()))
            .await
            .unwrap();
        channel
            .send(Outgoing::ToolCall {
                id: "c1".into(),
                name: "x".into(),
                args: "{}".into(),
            })
            .await
            .unwrap();
        channel
            .send(Outgoing::ToolResult {
                id: "c1".into(),
                output: "out".into(),
            })
            .await
            .unwrap();
        channel.send(Outgoing::Text("final ".into())).await.unwrap();
        channel.send(Outgoing::Text("report".into())).await.unwrap();
        assert_eq!(channel.report, "final report");
    }

    #[tokio::test]
    async fn reasoning_does_not_reset_the_report() {
        let mut channel = Oneshot::new("task".into());
        channel
            .send(Outgoing::Text("final report".into()))
            .await
            .unwrap();
        channel
            .send(Outgoing::Reasoning("postamble".into()))
            .await
            .unwrap();
        channel
            .send(Outgoing::Compacting("summary".into()))
            .await
            .unwrap();
        assert_eq!(channel.report, "final report");
    }
}
