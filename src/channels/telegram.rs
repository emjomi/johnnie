use std::{
    future::Future,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use johnnie::Outgoing;

use super::Channel;

const RICH_LIMIT: usize = 32_768;
const BLOCK_SEP: &str = "\n\n";
const DRAFT_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(3);
const NEW_SESSION_ACK: &str = "New session started.";
const NEW_COMMAND: &str = "new";

/// The twin of [`super::socket::serve`]: runs a fresh session over the channel
/// the last one handed back, so the update offset survives `/new`; a failed
/// session ends `serve` with `Err`.
pub async fn serve<F, Fut>(mut channel: Telegram, make_session: F) -> Result<()>
where
    F: Fn(Telegram) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Telegram>> + Send + 'static,
{
    channel.set_my_commands().await;
    loop {
        channel = make_session(channel).await?;
        info!("telegram session ended");
    }
}

#[derive(Deserialize)]
struct User {
    id: u64,
}

#[derive(Deserialize)]
struct Chat {
    r#type: String,
}

#[derive(Deserialize)]
struct Entity {
    r#type: String,
    offset: usize,
}

#[derive(Deserialize)]
struct Message {
    from: Option<User>,
    chat: Chat,
    text: Option<String>,
    entities: Option<Vec<Entity>>,
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct ApiResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

enum Part {
    Text(String),
    Reasoning(String),
    Tool {
        name: String,
        args: String,
        output: Option<String>,
    },
    Compacting(String),
}

impl Part {
    fn details(&self) -> Option<(String, String)> {
        match self {
            Self::Text(_) => None,
            Self::Reasoning(text) => {
                let body = text.trim();
                (!body.is_empty()).then(|| ("Thinking".to_string(), neutralize(body)))
            }
            Self::Tool { name, args, output } => output
                .as_deref()
                .map(str::trim)
                .filter(|body| !body.is_empty())
                .map(|body| (tool_summary(name, args), neutralize(body))),
            Self::Compacting(summary) => {
                let body = summary.trim();
                (!body.is_empty()).then(|| ("Compacting".to_string(), neutralize(body)))
            }
        }
    }
    fn render(&self, open: bool) -> String {
        match self.details() {
            Some((summary, body)) => details(open, &summary, &body),
            None => match self {
                Self::Text(text) => neutralize(text.trim()),
                Self::Reasoning(_) | Self::Compacting(_) => String::new(),
                Self::Tool { name, args, .. } => tool_summary(name, args),
            },
        }
    }
}

pub struct Telegram {
    client: reqwest::Client,
    bot_url: String,
    user_id: u64,
    offset: i64,
    draft_id: u64,
    last_draft: Option<Instant>,
    parts: Vec<Part>,
}

impl Telegram {
    pub fn new(token: &str, user_id: u64) -> Self {
        info!("ready for user {user_id}");

        Self {
            client: reqwest::Client::new(),
            bot_url: format!("https://api.telegram.org/bot{token}"),
            user_id,
            offset: 0,
            draft_id: 1,
            last_draft: None,
            parts: Vec::new(),
        }
    }
    async fn post(&self, method: &str, body: &Value) -> Result<()> {
        // Don't expose the bot token in errors.
        let response: ApiResponse<Value> = self
            .client
            .post(format!("{}/{method}", self.bot_url))
            .json(body)
            .send()
            .await
            .map_err(|err| err.without_url())
            .context(format!("{method} request"))?
            .json()
            .await
            .map_err(|err| err.without_url())
            .context(format!("{method} body"))?;

        anyhow::ensure!(
            response.ok,
            "{method}: {}",
            response.description.unwrap_or_default()
        );

        Ok(())
    }
    async fn set_my_commands(&self) {
        let body = json!({
            "commands": [{ "command": NEW_COMMAND, "description": "Start a new session" }],
        });
        // a failure is only cosmetic
        if let Err(err) = self.post("setMyCommands", &body).await {
            warn!("setMyCommands failed ({err:#})");
        }
    }
    async fn send_draft(&self, draft_id: u64, markdown: &str) -> Result<()> {
        let body = json!({
            "chat_id": self.user_id,
            "draft_id": draft_id,
            "rich_message": { "markdown": markdown },
        });
        self.post("sendRichMessageDraft", &body).await
    }
    async fn send_message(&self, markdown: &str) -> Result<()> {
        let body = json!({
            "chat_id": self.user_id,
            "rich_message": { "markdown": markdown },
        });
        self.post("sendRichMessage", &body).await
    }
    async fn draft(&mut self) {
        if self
            .last_draft
            .is_some_and(|time| time.elapsed() < DRAFT_INTERVAL)
        {
            return;
        }

        let markdown = self.draft_preview();
        if markdown.is_empty() {
            return;
        }

        self.last_draft = Some(Instant::now());

        if let Err(err) = self.send_draft(self.draft_id, &markdown).await {
            warn!("draft failed ({err:#})");
        }
    }
    async fn get_updates(&self, timeout: u64) -> Result<Vec<Update>> {
        let response: ApiResponse<Vec<Update>> = self
            .client
            .get(format!("{}/getUpdates", self.bot_url))
            .query(&[
                ("offset", self.offset),
                ("limit", 100),
                ("timeout", timeout as i64),
            ])
            .send()
            .await
            .map_err(|err| err.without_url())?
            .error_for_status()
            .map_err(|err| err.without_url())?
            .json()
            .await
            .map_err(|err| err.without_url())?;

        anyhow::ensure!(
            response.ok,
            "getUpdates: {}",
            response.description.unwrap_or_default()
        );

        Ok(response.result.unwrap_or_default())
    }
    async fn drain_updates(&mut self) {
        loop {
            let updates = match self.get_updates(0).await {
                Ok(updates) => updates,
                Err(err) => {
                    warn!("get_updates failed ({err:#})");
                    break;
                }
            };
            let Some(update) = updates.last() else {
                break;
            };
            self.offset = update.update_id + 1;
        }
    }
    fn append(&mut self, part: Part) {
        match (self.parts.last_mut(), &part) {
            (Some(Part::Text(last)), Part::Text(chunk))
            | (Some(Part::Reasoning(last)), Part::Reasoning(chunk)) => {
                last.push_str(chunk);
            }
            _ => self.parts.push(part),
        }
    }
    fn record_tool_result(&mut self, output: String) {
        let pending = self
            .parts
            .iter_mut()
            .find(|part| matches!(part, Part::Tool { output: None, .. }));
        if let Some(Part::Tool { output: out, .. }) = pending {
            *out = Some(output);
        } else {
            warn!("tool result without a matching tool call");
        }
    }
    /// Packs the current turn into a single draft, truncating the first block
    /// that does not fit.
    fn draft_preview(&self) -> String {
        let last = self.parts.len().saturating_sub(1);
        let mut blocks = Vec::new();
        let mut len = 0;

        for (i, part) in self.parts.iter().enumerate() {
            let open = i == last && matches!(part, Part::Reasoning(_) | Part::Tool { .. });
            let block = part.render(open);

            if block.is_empty() {
                continue;
            }

            let separator = if blocks.is_empty() {
                0
            } else {
                BLOCK_SEP.len()
            };
            let budget = RICH_LIMIT.saturating_sub(len + separator);
            let width = block.chars().count();

            if width <= budget {
                len += separator + width;
                blocks.push(block);
            } else {
                if let Some(excerpt) = excerpt(part, budget) {
                    blocks.push(excerpt);
                }
                break;
            }
        }
        blocks.join(BLOCK_SEP)
    }
}

/// Escapes everything the server parses in rich markdown: entities, tags and
/// media syntax.
fn neutralize(s: &str) -> String {
    s.replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace("![", "[")
}

fn tool_summary(name: &str, args: &str) -> String {
    format!("{} `{}`", name.replace('_', "\\_"), args.replace('`', "'"))
}

fn details(open: bool, summary: &str, body: &str) -> String {
    let open = if open { " open" } else { "" };
    format!("<details{open}><summary>{summary}</summary>\n{body}\n</details>")
}

/// Only a 4xx — 429 and 409 aside — or an `ok: false` reply fails the same
/// way again; everything else is retryable.
fn is_retryable(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<reqwest::Error>().is_some_and(|err| {
            match err.status() {
                // 429 (throttling) and 409 (a competing poller) pass on their own
                Some(status) if status.is_client_error() => matches!(status.as_u16(), 429 | 409),
                // a transport failure and a 5xx are worth another try
                _ => true,
            }
        })
    })
}

/// The message is the `/name` command: Telegram marks it with a `bot_command`
/// entity at offset 0; the first token may carry an `@botname` suffix.
fn is_command(text: &str, entities: Option<&[Entity]>, name: &str) -> bool {
    let command = format!("/{name}");
    entities
        .unwrap_or_default()
        .iter()
        .any(|entity| entity.r#type == "bot_command" && entity.offset == 0)
        && text.split_whitespace().next().is_some_and(|first| {
            first
                .split_once('@')
                .map_or(first, |(cmd, _)| cmd)
                .eq_ignore_ascii_case(&command)
        })
}

/// Splits a rendered part into API-sized blocks.
fn part_blocks(part: &Part) -> Vec<String> {
    let block = part.render(false);

    if block.is_empty() {
        return Vec::new();
    }

    if block.chars().count() <= RICH_LIMIT {
        return vec![block];
    }

    match part.details() {
        Some((summary, body)) => {
            let overhead = details(false, "", "").chars().count() + summary.chars().count();
            let budget = RICH_LIMIT.saturating_sub(overhead).max(1);
            split(&body, budget)
                .into_iter()
                .map(|piece| details(false, &summary, &piece))
                .collect()
        }
        None => split(&block, RICH_LIMIT),
    }
}

/// Produces a draft-only excerpt that fits `budget`.
/// The cut may break an HTML entity; final delivery uses the full rendering.
fn excerpt(part: &Part, budget: usize) -> Option<String> {
    if budget == 0 {
        return None;
    }
    let content = match part {
        Part::Text(text) => neutralize(text.trim()),
        Part::Reasoning(reasoning) => neutralize(reasoning.trim()),
        Part::Tool { name, args, output } => match output
            .as_deref()
            .map(str::trim)
            .filter(|body| !body.is_empty())
        {
            Some(body) => format!("{}\n{}", tool_summary(name, args), neutralize(body)),
            None => tool_summary(name, args),
        },
        Part::Compacting(summary) => neutralize(summary.trim()),
    };
    Some(if content.chars().count() <= budget {
        content
    } else {
        content.chars().take(budget - 1).collect::<String>() + "…"
    })
}

/// Splits `s` into chunks of at most `max` chars, preferring line breaks
/// and never splitting a supported HTML entity.
fn split(s: &str, max: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut piece = String::new();
    let mut piece_len = 0;

    for line in s.split_inclusive('\n') {
        if line.chars().count() > max {
            for char in line.chars() {
                if piece_len + 1 > max && piece_len > 0 {
                    let carry = piece.split_off(piece.len() - entity_tail(&piece));
                    pieces.push(std::mem::take(&mut piece));
                    piece = carry;
                    piece_len = piece.chars().count();
                }
                piece.push(char);
                piece_len += 1;
            }
        } else {
            let unit_len = line.chars().count();
            if piece_len + unit_len > max && piece_len > 0 {
                let carry = piece.split_off(piece.len() - entity_tail(&piece));
                if !piece.is_empty() {
                    pieces.push(std::mem::take(&mut piece));
                }
                piece = carry;
                piece_len = piece.chars().count();
                // a near-`max` line still can't share a piece with the carried entity
                if piece_len + unit_len > max {
                    pieces.push(std::mem::take(&mut piece));
                    piece_len = 0;
                }
            }
            piece.push_str(line);
            piece_len += unit_len;
        }
    }

    if piece_len > 0 {
        pieces.push(piece);
    }

    pieces
}

/// Returns the byte length of an incomplete HTML entity at the end.
fn entity_tail(s: &str) -> usize {
    let Some(amp) = s.rfind('&') else {
        return 0;
    };

    let tail = &s[amp..];

    match tail {
        "&amp;" | "&lt;" | "&gt;" => 0,
        tail if tail.len() <= 4 => tail.len(),
        _ => 0,
    }
}

/// Greedily pack whole blocks into messages of at most `RICH_LIMIT`.
fn pack(blocks: impl Iterator<Item = String>) -> Vec<String> {
    let mut messages = Vec::new();
    let mut current = String::new();
    let mut current_len = 0;
    for block in blocks {
        let block_len = block.chars().count();
        if current_len > 0 && current_len + BLOCK_SEP.len() + block_len > RICH_LIMIT {
            messages.push(std::mem::take(&mut current));
            current_len = 0;
        }
        if current_len > 0 {
            current.push_str(BLOCK_SEP);
            current_len += BLOCK_SEP.len();
        }
        current.push_str(&block);
        current_len += block_len;
    }
    if !current.is_empty() {
        messages.push(current);
    }
    messages
}

impl Channel for Telegram {
    async fn recv(&mut self) -> Result<Option<String>> {
        if self.offset == 0 {
            self.drain_updates().await;
        }

        loop {
            let updates = match self.get_updates(30).await {
                Ok(updates) => updates,
                Err(err) => {
                    if !is_retryable(&err) {
                        return Err(err);
                    }

                    warn!("get_updates failed ({err:#})");
                    tokio::time::sleep(RETRY_DELAY).await;
                    continue;
                }
            };

            for update in updates {
                self.offset = update.update_id + 1;
                let Some(message) = update.message else {
                    continue;
                };
                if message.chat.r#type != "private"
                    || !message.from.is_some_and(|user| user.id == self.user_id)
                {
                    continue;
                }
                let Some(text) = message.text else {
                    continue;
                };
                if is_command(&text, message.entities.as_deref(), NEW_COMMAND) {
                    // a command sent mid-turn lands here only after its turn ends
                    if let Err(err) = self.send_message(NEW_SESSION_ACK).await {
                        warn!("failed to ack /new ({err:#})");
                    }
                    return Ok(None);
                }
                self.draft_id += 1;
                self.last_draft = None;
                return Ok(Some(text));
            }
        }
    }
    async fn send(&mut self, event: Outgoing) -> Result<()> {
        match event {
            Outgoing::Text(text) => self.append(Part::Text(text)),
            Outgoing::Reasoning(text) => self.append(Part::Reasoning(text)),
            Outgoing::ToolCall { name, args } => self.parts.push(Part::Tool {
                name,
                args,
                output: None,
            }),
            Outgoing::ToolResult(output) => self.record_tool_result(output),
            Outgoing::Compacting(summary) => self.parts.push(Part::Compacting(summary)),
        }
        self.draft().await;
        Ok(())
    }
    async fn end_turn(&mut self) -> Result<()> {
        let parts = std::mem::take(&mut self.parts);
        self.last_draft = None;
        let mut failure = None;
        for message in pack(parts.iter().flat_map(part_blocks)) {
            if let Err(err) = self.send_message(&message).await {
                failure.get_or_insert(err);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entity(kind: &str, offset: usize) -> Entity {
        Entity {
            r#type: kind.into(),
            offset,
        }
    }

    #[test]
    fn commands_are_recognized_by_their_leading_bot_command_entity() {
        let tagged = [entity("bot_command", 0)];
        for text in ["/new", "/New", "/NEW@johnnie_bot", "/new right now"] {
            assert!(is_command(text, Some(&tagged), "new"), "{text}");
        }
        assert!(!is_command("/new", None, "new"));
        assert!(!is_command("/new", Some(&[entity("bold", 0)]), "new"));
        assert!(!is_command(
            "do it /new",
            Some(&[entity("bot_command", 5)]),
            "new"
        ));
        assert!(!is_command("/newbie", Some(&tagged), "new"));
        assert!(!is_command("renew", Some(&tagged), "new"));
    }

    fn client() -> reqwest::Client {
        // no_proxy: tests must not reach the loopback server through a proxy
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    /// A real request rejected with `status`, wrapped the way `get_updates`
    /// wraps its failures.
    async fn rejected(status: u16) -> anyhow::Error {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let responder = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            let _ = socket.read(&mut buf).await;
            let reply =
                format!("HTTP/1.1 {status} x\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        let err = client()
            .get(url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap_err();
        responder.await.unwrap();
        anyhow::Error::new(err).context("getUpdates request")
    }

    #[tokio::test]
    async fn transport_failures_are_retryable_even_when_wrapped() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener); // nothing listens anymore: connecting fails
        let err = anyhow::Error::new(
            client()
                .get(&url)
                .send()
                .await
                .map(|_| ())
                .map_err(|err| err.without_url())
                .unwrap_err(),
        );
        assert!(is_retryable(&err));
        assert!(is_retryable(&err.context("getUpdates request")));
    }

    #[tokio::test]
    async fn a_4xx_is_fatal_while_throttling_conflict_and_server_errors_are_retried() {
        assert!(!is_retryable(&rejected(400).await));
        assert!(is_retryable(&rejected(429).await));
        assert!(is_retryable(&rejected(409).await));
        assert!(is_retryable(&rejected(500).await));
    }

    #[test]
    fn an_ok_false_reply_is_fatal() {
        let err = anyhow::anyhow!("getUpdates: Unauthorized").context("getUpdates body");
        assert!(!is_retryable(&err));
    }

    fn telegram(parts: Vec<Part>) -> Telegram {
        Telegram {
            client: reqwest::Client::new(),
            bot_url: String::new(),
            user_id: 0,
            offset: 0,
            draft_id: 0,
            last_draft: None,
            parts,
        }
    }

    fn tool(args: &str, output: &str) -> Part {
        Part::Tool {
            name: "run_bash".into(),
            args: args.into(),
            output: Some(output.into()),
        }
    }

    fn big_body() -> String {
        (0..6000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn assert_fits(messages: &[String]) {
        assert!(messages.iter().all(|m| m.chars().count() <= RICH_LIMIT));
    }

    fn bodies(blocks: &[String]) -> String {
        blocks
            .iter()
            .map(|b| {
                b.split_once('\n')
                    .unwrap()
                    .1
                    .strip_suffix("\n</details>")
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn markup_never_survives_into_the_api() {
        let text = r#"a < b && c ![x](http://d/e.png);"#;
        assert_eq!(
            Part::Text(text.into()).render(false),
            r#"a &lt; b && c [x](http://d/e.png);"#
        );
        let args = r#"{"command": "a && b < c && `d` ![e](f) \g"}"#;
        assert_eq!(
            tool_summary("run_bash", args),
            r#"run\_bash `{"command": "a && b < c && 'd' ![e](f) \g"}`"#
        );
    }

    #[test]
    fn a_bare_tool_line_cannot_open_italics() {
        assert_eq!(
            tool_summary("run_bash", r"grep -o '^[A-Z_]*' .env && sort"),
            r"run\_bash `grep -o '^[A-Z_]*' .env && sort`"
        );
    }

    #[test]
    fn overlong_parts_split_losslessly() {
        let body = big_body();
        let blocks = part_blocks(&tool("{}", &body));
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert_eq!(bodies(&blocks), neutralize(body.trim()));

        let blocks = part_blocks(&Part::Text(body.clone()));
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert_eq!(blocks.concat(), neutralize(&body));

        let entity_body = "a & b <c> &\n<d> e & f\n".repeat(6000);
        let blocks = part_blocks(&Part::Reasoning(entity_body.clone()));
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert_eq!(bodies(&blocks), neutralize(entity_body.trim()));

        let line = "&<x>".repeat(RICH_LIMIT / 3);
        let blocks = part_blocks(&Part::Reasoning(line.clone()));
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert_eq!(bodies(&blocks), neutralize(&line));

        let line = "π-€—".repeat(RICH_LIMIT / 4 + 1);
        let blocks = part_blocks(&Part::Text(line.clone()));
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert_eq!(blocks.concat(), line);

        let body = big_body();
        let blocks = part_blocks(&Part::Compacting(body.clone()));
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert!(
            blocks
                .iter()
                .all(|b| b.contains("<summary>Compacting</summary>"))
        );
        assert_eq!(bodies(&blocks), neutralize(body.trim()));
    }

    #[test]
    fn compaction_renders_as_a_closed_details_block() {
        let part = Part::Compacting("  did things \n".into());
        assert_eq!(
            part.render(false),
            "<details><summary>Compacting</summary>\ndid things\n</details>"
        );
        assert!(Part::Compacting("  ".into()).render(false).is_empty());
    }

    #[test]
    fn split_never_yields_empty_or_overlong_pieces() {
        // each case: a line ending in a bare `&` followed by a line near `max`
        for (max, head, line) in [
            (10, 6, 10),
            (10, 9, 10),
            (12, 11, 12),
            (RICH_LIMIT - 40, RICH_LIMIT - 38, RICH_LIMIT - 40),
        ] {
            let input = "a".repeat(head) + "&\n" + &"b".repeat(line);
            let pieces = split(&input, max);
            assert!(
                pieces
                    .iter()
                    .all(|p| !p.is_empty() && p.chars().count() <= max),
                "pieces: {:?}",
                pieces.iter().map(|p| p.chars().count()).collect::<Vec<_>>()
            );
            assert_eq!(pieces.concat(), input);
        }
    }

    #[test]
    fn packed_messages_stay_within_the_limit() {
        let blocks = part_blocks(&tool("{}", &big_body()));
        let messages = pack(blocks.iter().cloned());
        assert!(messages.len() > 1);
        assert_fits(&messages);
        assert_eq!(messages.join(BLOCK_SEP), blocks.join(BLOCK_SEP));
    }

    #[test]
    fn draft_preview_stays_within_the_limit() {
        let draft =
            telegram(vec![Part::Text("intro".into()), tool("{}", &big_body())]).draft_preview();
        assert!(draft.chars().count() <= RICH_LIMIT);
        assert!(draft.starts_with("intro\n\nrun\\_bash"));
        assert!(draft.ends_with('…'));

        let dense = "&<>".repeat(RICH_LIMIT / 3 + 1);
        let draft = telegram(vec![
            Part::Reasoning(dense.clone()),
            Part::Text("tail".into()),
        ])
        .draft_preview();
        assert!(draft.chars().count() <= RICH_LIMIT);
        assert!(draft.ends_with('…'));

        let part = tool(r#"{"command": "a && b && c"}"#, &big_body());
        let draft = telegram(vec![Part::Text("x".repeat(RICH_LIMIT - 100)), part]).draft_preview();
        assert!(draft.chars().count() <= RICH_LIMIT);
        assert!(draft.ends_with('…'));
        assert!(draft.contains("a && b && c"));
    }

    #[test]
    fn empty_details_never_reach_the_api() {
        let pending = Part::Tool {
            name: "web_fetch".into(),
            args: "{}".into(),
            output: None,
        };
        assert_eq!(pending.render(true), "web\\_fetch `{}`");
        let draft = telegram(vec![Part::Text("intro".into()), pending]).draft_preview();
        assert_eq!(draft, "intro\n\nweb\\_fetch `{}`");

        let bash = Part::Tool {
            name: "run_bash".into(),
            args: r#"{"command": "a && b"}"#.into(),
            output: None,
        };
        assert_eq!(bash.render(true), r#"run\_bash `{"command": "a && b"}`"#);
    }
}
