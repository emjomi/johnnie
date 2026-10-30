use std::{io, path::Path};

use jiff::Zoned;
use rig::message::Message;
use serde::Serialize;
use tokio::{io::AsyncWriteExt, sync::Mutex};
use tracing::warn;
use uuid::Uuid;

// whose line an entry is, flattened into every entry so every line stands alone
#[derive(Serialize)]
pub struct Source {
    pub timestamp: Zoned,
    pub session: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<Uuid>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Entry<'a> {
    Message {
        #[serde(flatten)]
        source: &'a Source,
        message: &'a Message,
    },
    Compaction {
        #[serde(flatten)]
        source: &'a Source,
        summary: &'a str,
    },
    TurnFailed {
        #[serde(flatten)]
        source: &'a Source,
        error: &'a str,
    },
}

// the batch of one finished turn — its messages around the in-force summary's
// `cut`, then its failure, if any
pub fn batch<'a>(
    source: &'a Source,
    run: Option<&'a [Message]>,
    cut: usize,
    summary: Option<&'a str>,
    error: Option<&'a str>,
) -> Vec<Entry<'a>> {
    let run = run.unwrap_or_default();
    let cut = cut.min(run.len());
    let message = |message: &'a Message| Entry::Message { source, message };
    let mut entries = Vec::new();
    entries.extend(run[..cut].iter().map(&message));
    if let Some(summary) = summary {
        entries.push(Entry::Compaction { source, summary });
    }
    entries.extend(run[cut..].iter().map(&message));
    if let Some(error) = error {
        entries.push(Entry::TurnFailed { source, error });
    }
    entries
}

// every session log is written under this one lock, so no two batches ever
// interleave in a file
static LOCK: Mutex<()> = Mutex::const_new(());

fn render(entries: &[Entry<'_>]) -> String {
    let mut text = String::new();
    for entry in entries {
        match serde_json::to_string(entry) {
            Ok(line) => {
                text.push_str(&line);
                text.push('\n');
            }
            Err(err) => warn!("dropped an unloggable line ({err:#})"),
        }
    }
    text
}

// appends the whole batch as one write under the one lock, creating the log's dir
pub async fn record(log: &Path, entries: &[Entry<'_>]) -> io::Result<()> {
    let lines = render(entries);
    if lines.is_empty() {
        return Ok(());
    }
    let _guard = LOCK.lock().await;
    let dir = log
        .parent()
        .expect("a transcript path always names a file in a dir");
    tokio::fs::create_dir_all(dir).await?;
    tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .await?
        .write_all(lines.as_bytes())
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(entries: &[Entry<'_>]) -> Vec<String> {
        render(entries).lines().map(str::to_string).collect()
    }

    fn source(parent: Option<Uuid>) -> Source {
        Source {
            timestamp: Zoned::now(),
            session: Uuid::from_u128(1),
            parent,
        }
    }

    #[test]
    fn a_batch_renders_one_line_per_entry() {
        let run = [Message::user("one"), Message::assistant("two")];
        let source = source(None);
        assert_eq!(lines(&batch(&source, Some(&run), 1, None, None)).len(), 2);
        assert!(render(&batch(&source, Some(&[]), 0, None, None)).is_empty());
    }

    #[tokio::test]
    async fn a_record_appends_its_batch_under_a_created_dir() {
        // pid-suffixed so parallel test runs cannot clash
        let log = std::env::temp_dir()
            .join(format!("johnnie-recorder-test-{}", std::process::id()))
            .join("transcript.jsonl");
        let _ = tokio::fs::remove_dir_all(log.parent().unwrap()).await;
        let source = source(None);
        let run = [Message::user("one")];
        record(&log, &batch(&source, Some(&run), 0, None, None))
            .await
            .unwrap();
        record(&log, &batch(&source, None, 0, None, Some("boom")))
            .await
            .unwrap();
        record(&log, &batch(&source, Some(&[]), 0, None, None))
            .await
            .unwrap(); // an empty batch must not touch the file
        let content = tokio::fs::read_to_string(&log).await.unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "both batches appended in order");
        assert!(lines[0].contains("one"), "{}", lines[0]);
        assert!(lines[1].contains("boom"), "{}", lines[1]);
        tokio::fs::remove_dir_all(log.parent().unwrap())
            .await
            .unwrap();
    }

    #[test]
    fn entries_are_self_containing_single_lines() {
        let run = [Message::user("prompt"), Message::assistant("answer")];
        let source = source(Some(Uuid::from_u128(2)));
        let entries = batch(&source, Some(&run), 0, None, None);
        for line in lines(&entries) {
            assert!(
                !line.contains('\n'),
                "an entry must occupy one line: {line}"
            );
            assert!(
                line.contains(&format!("\"session\":\"{}\"", source.session)),
                "{line}"
            );
            assert!(
                line.contains(&format!("\"parent\":\"{}\"", source.parent.unwrap())),
                "{line}"
            );
            assert!(
                line.contains(&format!("\"timestamp\":\"{}\"", source.timestamp)),
                "{line}"
            );
        }
    }

    #[test]
    fn a_root_line_carries_no_parent() {
        let source = source(None);
        let run = [Message::user("prompt")];
        let entries = batch(&source, Some(&run), 0, None, None);
        assert!(!lines(&entries)[0].contains("parent"));
    }

    #[test]
    fn a_settled_turn_archives_its_messages_around_the_summary_cut() {
        let source = source(None);
        let run = [
            Message::user("prompt"),
            Message::assistant("kept"),
            Message::user("tail"),
        ];
        let entries = batch(&source, Some(&run), 1, Some("the summary"), None);
        let lines = lines(&entries);
        let [prompt, summary, kept, tail] = lines.as_slice() else {
            panic!("the turn must archive its cut, its summary and its tail: {lines:?}");
        };
        assert!(
            prompt.contains("prompt") && prompt.contains("\"role\":\"user\""),
            "{prompt}"
        );
        assert!(
            summary.contains("\"type\":\"compaction\"") && summary.contains("the summary"),
            "{summary}"
        );
        assert!(kept.contains("kept"), "{kept}");
        assert!(tail.contains("tail"), "{tail}");
    }

    #[test]
    fn a_failed_turn_archives_only_its_summary_and_its_error() {
        let source = source(None);
        let entries = batch(&source, None, 7, Some("a leftover summary"), Some("boom"));
        let lines = lines(&entries);
        let [summary, failure] = lines.as_slice() else {
            panic!("a failed turn archives its summary and its error: {lines:?}");
        };
        assert!(summary.contains("\"type\":\"compaction\""), "{summary}");
        assert!(
            failure.contains("\"type\":\"turn_failed\"") && failure.contains("boom"),
            "{failure}"
        );
    }

    #[test]
    fn a_failed_turn_without_a_summary_leaves_only_its_error() {
        let source = source(None);
        let entries = batch(&source, None, 0, None, Some("boom"));
        let lines = lines(&entries);
        let [failure] = lines.as_slice() else {
            panic!("a failed turn without a summary leaves just its error: {lines:?}");
        };
        assert!(
            failure.contains("\"type\":\"turn_failed\"") && failure.contains("boom"),
            "{failure}"
        );
    }
}
