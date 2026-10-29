//! The session log: every message every session finishes, one JSON line
//! each, appended to the `transcript.jsonl` of its root's dir (see
//! [`crate::session::session_path`]) as its turn settles — a turn reaches
//! the log whole or not at all, whatever killed it.
//!
//! Reader contract:
//! - every line stands alone: `timestamp` (RFC 3339 of the turn's end with
//!   its offset and zone annotation), `session` (the session's uuid in the
//!   hyphenated form serde renders a `Uuid` by — the very form a root's dir
//!   is named by) and, for a subagent, `parent`;
//! - a line that does not parse, and a `type` a reader does not know, are
//!   skipped: the format grows by gaining types, never by migrating a file;
//! - a turn's whole batch is one write under one process-wide lock;
//! - the resume invariant: a session's history rebuilds from its last
//!   `compaction` line's `summary` plus the `message` lines after it — the
//!   line sits exactly where that summary cut the transcript.

use std::{io, path::Path};

use jiff::Zoned;
use rig::message::Message;
use serde::Serialize;
use tokio::{io::AsyncWriteExt, sync::Mutex};
use tracing::warn;
use uuid::Uuid;

/// Whose line an entry is; flattened into every entry, so every line
/// stands alone (see the module docs).
#[derive(Serialize)]
pub struct Source {
    /// When the turn ended: every line of its batch is stamped with it.
    pub timestamp: Zoned,
    /// The session that finished the turn.
    pub session: Uuid,
    /// The session that spawned it — absent for a root's own lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<Uuid>,
}

/// One line of the log.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Entry<'a> {
    /// A finished message verbatim as rig keeps it — as the model saw it:
    /// a malformed tool call keeps its raw arguments.
    Message {
        #[serde(flatten)]
        source: &'a Source,
        message: &'a Message,
    },
    /// The summary now standing for the `message` lines before it.
    Compaction {
        #[serde(flatten)]
        source: &'a Source,
        summary: &'a str,
    },
    /// The error that ended the turn: the whole record of a turn that never
    /// settled, and an extra line after its messages for one that settled
    /// but could not be delivered.
    TurnFailed {
        #[serde(flatten)]
        source: &'a Source,
        error: &'a str,
    },
}

/// The batch of one finished turn, in the model's own order: a settled run's
/// messages around its in-force summary's `cut`; a run that never settled
/// keeps only the summary its turn resumes from, and the error.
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

/// The one lock every session log is written under, so no two batches ever
/// interleave in a file. Its `tokio` guard crosses the write's `await`s and
/// cannot poison.
static LOCK: Mutex<()> = Mutex::const_new(());

/// The batch as the text to append: one line per entry; an entry that does
/// not serialize is a `warn!` and a dropped line.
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

/// Appends `entries` to the log at `log` as one line per entry: the whole
/// batch is one write under the one lock, creating the log's dir. A failure
/// is the caller's to weigh: for a session's turn it must cost no more than
/// the dropped batch.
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
        // pid-suffixed: a parallel test run (or another user's) must not clash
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
            .unwrap(); // never touches the file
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
