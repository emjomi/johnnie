use std::{future::Future, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;
use tracing::{info, warn};

use johnnie::Outgoing;

use super::Channel;

const RICH_LIMIT: usize = 32_768;
/// The cap on a tool call's shown arguments: it keeps `Part::blocks`' body
/// budget positive, so every block fits one API message; full args live in
/// the proxy's flow dump.
const SUMMARY_ARGS_LIMIT: usize = RICH_LIMIT / 2;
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

/// A Bot API body: a real failure comes with a non-2xx status, which
/// `error_for_status` rejects before its body is ever read, so only a success
/// status carrying an `ok: false` can name its failure here — and it repeats.
#[derive(Deserialize)]
struct ApiResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

impl<T> ApiResponse<T> {
    fn into_result(self, method: &str) -> Result<Option<T>> {
        ensure!(
            self.ok,
            "{method}: {}",
            self.description.unwrap_or_default()
        );
        Ok(self.result)
    }
}

enum Part {
    Text(String),
    Reasoning(String),
    Tool {
        id: String,
        name: String,
        args: String,
        output: Option<String>,
    },
    Compacting(String),
}

impl Part {
    /// The part's `<details>` summary and body, once it has a non-empty body.
    fn as_details(&self) -> Option<(String, String)> {
        let body = |summary: &str, text: &str| {
            let body = text.trim();
            (!body.is_empty()).then(|| (summary.to_string(), neutralize(body)))
        };
        match self {
            Self::Text(_) => None,
            Self::Reasoning(text) => body("Thinking", text),
            Self::Tool {
                name, args, output, ..
            } => output
                .as_deref()
                .map(str::trim)
                .filter(|body| !body.is_empty())
                .map(|body| (tool_summary(name, args), neutralize(body))),
            Self::Compacting(summary) => body("Compacting", summary),
        }
    }
    /// What this part renders to with no body to put under a `<details>`.
    fn bare(&self) -> String {
        match self {
            Self::Tool { name, args, .. } => tool_summary(name, args),
            Self::Text(text) => neutralize(text.trim()),
            Self::Reasoning(_) | Self::Compacting(_) => String::new(),
        }
    }
    fn render(&self, open: bool) -> String {
        match self.as_details() {
            Some((summary, body)) => details(open, &summary, &body),
            None => self.bare(),
        }
    }
    fn is_blank(&self) -> bool {
        match self {
            Self::Text(text) | Self::Reasoning(text) | Self::Compacting(text) => {
                text.trim().is_empty()
            }
            Self::Tool { .. } => false,
        }
    }
    fn render_len(&self) -> usize {
        self.render(false).chars().count()
    }
    /// Splits this part's rendering into API-sized blocks.
    fn blocks(&self) -> Vec<String> {
        match self.as_details() {
            Some((summary, body)) => {
                let block = details(false, &summary, &body);
                if block.chars().count() <= RICH_LIMIT {
                    return vec![block];
                }
                let overhead = details(false, "", "").chars().count() + summary.chars().count();
                let budget = RICH_LIMIT.saturating_sub(overhead).max(1);
                split(&body, budget)
                    .into_iter()
                    .map(|piece| details(false, &summary, &piece))
                    .collect()
            }
            None => split(&self.bare(), RICH_LIMIT),
        }
    }
    /// The part's draft preview: its content unwrapped from the `<details>`,
    /// ellipsized to `budget` chars.
    fn excerpt(&self, budget: usize) -> Option<String> {
        if budget == 0 {
            return None;
        }
        let content = match self.as_details() {
            Some((summary, body)) => format!("{summary}\n{body}"),
            None => self.bare(),
        };
        Some(ellipsize(&content, budget))
    }
}

pub struct Telegram {
    client: reqwest::Client,
    bot_url: String,
    user_id: u64,
    offset: i64,
    draft_id: u64,
    last_draft: Option<Instant>,
    /// The message under assembly: everything streamed since it began.
    parts: Vec<Part>,
    /// The messages a failed flush deferred, retried before anything newer.
    /// A draft deliberately previews only the message under assembly, never
    /// one of these.
    deferred: Vec<String>,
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
            deferred: Vec::new(),
        }
    }
    /// Publishes the command menu; a failure is only cosmetic.
    async fn set_my_commands(&self) {
        let body = json!({
            "commands": [{ "command": NEW_COMMAND, "description": "Start a new session" }],
        });
        if let Err(err) = self.post("setMyCommands", &body).await {
            warn!("setMyCommands failed ({err:#})");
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
            .error_for_status()
            .map_err(|err| err.without_url())
            .context(format!("{method} status"))?
            .json()
            .await
            .map_err(|err| err.without_url())
            .context(format!("{method} body"))?;

        response.into_result(method)?;
        Ok(())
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

        Ok(response.into_result("getUpdates")?.unwrap_or_default())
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
    /// Streams a part into the message under assembly, delivering that
    /// message first when the part opens a new one.
    async fn stream(&mut self, part: Part) {
        let Some(part) = self.merge(part) else {
            return;
        };
        // an undeliverable message must not abort its turn
        if self.opens_message(&part)
            && let Err(err) = self.flush().await
        {
            warn!("message failed ({err:#})");
        }
        self.parts.push(part);
    }
    /// Continues the tail part with `part` when both are text or both are
    /// reasoning, and hands back `None`; else `Some(part)`.
    fn merge(&mut self, part: Part) -> Option<Part> {
        match (self.parts.last_mut(), &part) {
            (Some(Part::Text(tail)), Part::Text(chunk))
            | (Some(Part::Reasoning(tail)), Part::Reasoning(chunk)) => {
                tail.push_str(chunk);
                None
            }
            _ => Some(part),
        }
    }
    fn opens_message(&self, part: &Part) -> bool {
        // a part that renders to nothing has nothing to open
        if part.is_blank() {
            return false;
        }
        // a message must not be delivered while any of its tool calls still
        // awaits its result; a call dropped by a terminated batch (rig never
        // surfaces its result) waits all the way to `end_turn`
        if self
            .parts
            .iter()
            .any(|part| matches!(part, Part::Tool { output: None, .. }))
        {
            return false;
        }
        // an answer must not be buried under the activity that led up to it
        matches!(part, Part::Text(_)) || self.over_the_limit()
    }
    /// Whether the message under assembly is past one API message: the parts'
    /// whole-render widths, a lower bound of their packed width.
    fn over_the_limit(&self) -> bool {
        let mut len = 0;
        for part in &self.parts {
            let width = part.render_len();
            if width > 0 {
                len += (len > 0) as usize * BLOCK_SEP.len() + width;
            }
        }
        len > RICH_LIMIT
    }
    fn record_tool_result(&mut self, id: &str, output: String) {
        let Some(Part::Tool { output: out, .. }) = self
            .parts
            .iter_mut()
            .find(|part| matches!(part, Part::Tool { id: call, output: None, .. } if call == id))
        else {
            warn!("tool result {id} without a matching tool call");
            return;
        };
        *out = Some(output);
    }
    /// Empties the message under assembly into the API messages its parts pack into.
    fn take_messages(&mut self) -> Vec<String> {
        pack(
            std::mem::take(&mut self.parts)
                .iter()
                .flat_map(Part::blocks),
        )
    }
    /// Delivers the message under assembly and starts the next one; a sent
    /// message clears the draft previewing it, so only a delivered message
    /// rotates the draft id the next message animates under.
    async fn flush(&mut self) -> Result<()> {
        if self.parts.is_empty() && self.deferred.is_empty() {
            return Ok(());
        }

        let mut messages = std::mem::take(&mut self.deferred);
        messages.extend(self.take_messages());

        let mut failure = None;
        let mut sent = 0;
        let mut deferred = None;
        for (i, message) in messages.iter().enumerate() {
            match self.send_message(message).await {
                Ok(()) => sent += 1,
                // stop at the first retryable failure: no message may
                // overtake one that still awaits its delivery
                Err(err) if is_retryable(&err) => {
                    deferred = Some(i);
                    failure = Some(err);
                    break;
                }
                // a failure the API will repeat refuses this message forever:
                // drop it alone and still deliver everything behind it
                Err(err) => {
                    warn!("dropped an undeliverable message ({err:#})");
                    failure = Some(err);
                }
            }
        }
        if let Some(i) = deferred {
            self.deferred.extend(messages.into_iter().skip(i));
        }

        if sent > 0 {
            self.draft_id += 1;
            self.last_draft = None;
        }

        failure.map_or(Ok(()), Err)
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
    /// Packs the message under assembly into a single draft, truncating the
    /// first block that does not fit.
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
                if let Some(excerpt) = part.excerpt(budget) {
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
    let shown = ellipsize(&args.replace('`', "'"), SUMMARY_ARGS_LIMIT);
    format!("{} `{}`", name.replace('_', "\\_"), shown)
}

/// Cuts `s` to at most `width` chars, ending the cut with `…` and sparing a
/// supported HTML entity from the break; `width` is never zero.
fn ellipsize(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    let mut cut: String = s.chars().take(width - 1).collect();
    cut.truncate(cut.len() - entity_tail(&cut));
    cut.push('…');
    cut
}

fn details(open: bool, summary: &str, body: &str) -> String {
    let open = if open { " open" } else { "" };
    format!("<details{open}><summary>{summary}</summary>\n{body}\n</details>")
}

/// Splits `s` into non-empty chunks of at most `max` chars, preferring line
/// breaks and sparing a supported HTML entity from a cut where one fits
/// within `max`; an entity wider than `max` stands as a chunk itself.
fn split(s: &str, max: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut piece = String::new();
    let mut piece_len = 0;

    for line in s.split_inclusive('\n') {
        if line.chars().count() > max {
            for char in line.chars() {
                if piece_len + 1 > max && piece_len > 0 {
                    piece_len = carry_tail(&mut pieces, &mut piece);
                    // an entity tail too wide for `max` is a piece by itself:
                    // the bound holds even where the entity cannot be spared
                    if piece_len + 1 > max {
                        pieces.push(std::mem::take(&mut piece));
                        piece_len = 0;
                    }
                }
                piece.push(char);
                piece_len += 1;
            }
        } else {
            let unit_len = line.chars().count();
            if piece_len + unit_len > max && piece_len > 0 {
                piece_len = carry_tail(&mut pieces, &mut piece);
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

/// Flushes the finished front of `piece`, keeping its incomplete entity tail
/// for the next piece, and hands back that carry's width.
fn carry_tail(pieces: &mut Vec<String>, piece: &mut String) -> usize {
    let carry = piece.split_off(piece.len() - entity_tail(piece));
    if !piece.is_empty() {
        pieces.push(std::mem::take(piece));
    }
    *piece = carry;
    piece.chars().count()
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

/// A transport failure, a 5xx and a 429 (throttling) or 409 (a competing
/// poller) are worth another try; every other 4xx is a failure the API will
/// repeat, and so is an `ok: false` on a success status — it names no status
/// to say otherwise.
fn is_retryable(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|err| match err.status() {
                Some(status) if status.is_client_error() => matches!(status.as_u16(), 429 | 409),
                _ => true,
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
                    // a command sent mid-turn lands here only after its turn
                    // ends, and its ack waits behind anything a failed flush
                    // has deferred
                    if let Err(err) = self.flush().await {
                        warn!("message failed ({err:#})");
                    }
                    if let Err(err) = self.send_message(NEW_SESSION_ACK).await {
                        warn!("failed to ack /new ({err:#})");
                    }
                    return Ok(None);
                }
                return Ok(Some(text));
            }
        }
    }
    async fn send(&mut self, event: Outgoing) -> Result<()> {
        match event {
            Outgoing::Text(text) => self.stream(Part::Text(text)).await,
            Outgoing::Reasoning(text) => self.stream(Part::Reasoning(text)).await,
            Outgoing::ToolCall { id, name, args } => {
                self.stream(Part::Tool {
                    id,
                    name,
                    args,
                    output: None,
                })
                .await
            }
            Outgoing::Compacting(summary) => self.stream(Part::Compacting(summary)).await,
            // a result belongs to the part its call opened, so it opens nothing
            Outgoing::ToolResult { id, output } => self.record_tool_result(&id, output),
        }
        self.draft().await;
        Ok(())
    }
    async fn end_turn(&mut self) -> Result<()> {
        self.flush().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Mutex;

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

    /// A real request rejected with `status`, wrapped the way the channel
    /// wraps its request failures.
    async fn rejected(status: u16) -> anyhow::Error {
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
    fn an_ok_false_on_a_success_status_is_a_fatal_refusal() {
        let response: ApiResponse<Value> =
            serde_json::from_str(r#"{"ok":false,"description":"Bad Request"}"#).unwrap();
        assert!(!is_retryable(
            &response.into_result("sendRichMessage").unwrap_err()
        ));
        let response: ApiResponse<Vec<Update>> = serde_json::from_str(r#"{"ok":true}"#).unwrap();
        assert!(response.into_result("getUpdates").unwrap().is_none());
    }

    /// A channel pointed at a stand-in API at `bot_url`.
    fn live_channel(bot_url: &str) -> Telegram {
        Telegram {
            client: client(),
            bot_url: bot_url.to_string(),
            user_id: 1,
            offset: 0,
            draft_id: 1,
            last_draft: Some(Instant::now()),
            parts: Vec::new(),
            deferred: Vec::new(),
        }
    }

    /// A channel with a hand-built message under assembly.
    fn telegram(parts: Vec<Part>) -> Telegram {
        Telegram {
            parts,
            ..live_channel("")
        }
    }

    fn tool(args: &str, output: &str) -> Part {
        Part::Tool {
            id: "call".into(),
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
        // a bare tool line keeps its code span's markup as is
        assert_eq!(
            tool_summary("run_bash", r"grep -o '^[A-Z_]*' .env && sort"),
            r"run\_bash `grep -o '^[A-Z_]*' .env && sort`"
        );
    }

    #[test]
    fn a_huge_tool_call_is_truncated_to_fit() {
        let summary = tool_summary("run_bash", &"x".repeat(RICH_LIMIT));
        assert!(summary.ends_with("…`"));
        assert_eq!(
            summary.chars().count(),
            "run\\_bash ``".chars().count() + SUMMARY_ARGS_LIMIT
        );
        // a huge call's blocks all fit one API message, result arrived or not
        for output in [None, Some("done".to_string())] {
            let part = Part::Tool {
                id: "call".into(),
                name: "spawn_agent".into(),
                args: "\u{1f600}".repeat(RICH_LIMIT),
                output,
            };
            assert_fits(&part.blocks());
        }
    }

    #[test]
    fn overlong_parts_split_losslessly() {
        let body = big_body();
        let blocks = tool("{}", &body).blocks();
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert_eq!(bodies(&blocks), neutralize(body.trim()));

        let blocks = Part::Text(body.clone()).blocks();
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert_eq!(blocks.concat(), neutralize(&body));

        let entity_body = "a & b <c> &\n<d> e & f\n".repeat(6000);
        let blocks = Part::Reasoning(entity_body.clone()).blocks();
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert_eq!(bodies(&blocks), neutralize(entity_body.trim()));

        let line = "&<x>".repeat(RICH_LIMIT / 3);
        let blocks = Part::Reasoning(line.clone()).blocks();
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert_eq!(bodies(&blocks), neutralize(&line));

        let line = "π-€—".repeat(RICH_LIMIT / 4 + 1);
        let blocks = Part::Text(line.clone()).blocks();
        assert!(blocks.len() > 1);
        assert_fits(&blocks);
        assert_eq!(blocks.concat(), line);

        let body = big_body();
        let blocks = Part::Compacting(body.clone()).blocks();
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

        // the bound holds for every max: where an entity tail is too wide
        // for the budget, it is the tail that becomes its own piece
        for max in 1..=8 {
            let input = "a&<b&gt;c&".repeat(3);
            let pieces = split(&input, max);
            assert!(
                !pieces.is_empty()
                    && pieces
                        .iter()
                        .all(|p| !p.is_empty() && p.chars().count() <= max),
                "max {max}: pieces {:?} over {max}",
                pieces.iter().map(|p| p.chars().count()).collect::<Vec<_>>()
            );
            assert_eq!(pieces.concat(), input);
        }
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
        let unanswered = Part::Tool {
            id: "call".into(),
            name: "web_fetch".into(),
            args: "{}".into(),
            output: None,
        };
        assert_eq!(unanswered.render(true), "web\\_fetch `{}`");
        let draft = telegram(vec![Part::Text("intro".into()), unanswered]).draft_preview();
        assert_eq!(draft, "intro\n\nweb\\_fetch `{}`");

        let bash = Part::Tool {
            id: "call".into(),
            name: "run_bash".into(),
            args: r#"{"command": "a && b"}"#.into(),
            output: None,
        };
        assert_eq!(bash.render(true), r#"run\_bash `{"command": "a && b"}`"#);
    }

    /// The messages a turn delivers: its parts streamed through the real
    /// `send`/`end_turn` against an API that accepts everything, drafts out.
    async fn delivered(turn: Vec<Part>) -> Vec<String> {
        let (url, seen) = api("[]", SEND_OK).await;
        let mut channel = live_channel(&format!("http://{url}"));

        for (i, part) in turn.into_iter().enumerate() {
            match part {
                Part::Text(text) => channel.send(Outgoing::Text(text)).await.unwrap(),
                Part::Reasoning(reasoning) => {
                    channel.send(Outgoing::Reasoning(reasoning)).await.unwrap()
                }
                Part::Compacting(summary) => {
                    channel.send(Outgoing::Compacting(summary)).await.unwrap()
                }
                Part::Tool {
                    name, args, output, ..
                } => {
                    let id = format!("call {i}");
                    channel
                        .send(Outgoing::ToolCall {
                            id: id.clone(),
                            name,
                            args,
                        })
                        .await
                        .unwrap();
                    if let Some(output) = output {
                        channel
                            .send(Outgoing::ToolResult { id, output })
                            .await
                            .unwrap();
                    }
                }
            }
        }
        channel.end_turn().await.unwrap();

        let seen = seen.lock().await;
        seen.iter()
            .filter(|(method, _)| method == "sendRichMessage")
            .map(|(_, markdown)| markdown.clone())
            .collect()
    }

    fn text(text: &str) -> Part {
        Part::Text(text.into())
    }

    fn reasoning(text: &str) -> Part {
        Part::Reasoning(text.into())
    }

    /// What a stand-in API answers a send with: a delivered message, a 400
    /// refusal, a 429 throttle — a real one carrying its `ok: false` body.
    const SEND_OK: &[u8] =
        b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{\"ok\":true,\"result\":true}";
    const SEND_REJECTED: &[u8] = b"HTTP/1.1 400 Bad Request\r\nconnection: close\r\n\r\n{\"ok\":false,\"description\":\"Bad Request: message text is empty\"}";
    const SEND_THROTTLED: &[u8] = b"HTTP/1.1 429 Too Many Requests\r\nconnection: close\r\n\r\n{\"ok\":false,\"error_code\":429,\"description\":\"Too Many Requests: retry after 3\"}";

    /// A `getUpdates` reply with one private `/new` from the channel's user.
    const NEW_UPDATE: &str = r#"[{"update_id":1,"message":{"from":{"id":1},"chat":{"type":"private"},"text":"/new","entities":[{"type":"bot_command","offset":0,"length":4}]}}]"#;

    /// Reads one request from a stand-in API: the method out of its request
    /// line and the `rich_message` markdown out of its body, empty where
    /// there is none (`getUpdates` is a GET).
    async fn read_request(socket: &mut tokio::net::TcpStream) -> (String, String) {
        let mut head = Vec::new();
        let mut byte = [0; 1];
        while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).await.unwrap() > 0 {
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let size: usize = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, size)| size.trim().parse().ok())
            .unwrap_or(0);
        let mut body = vec![0; size];
        socket.read_exact(&mut body).await.unwrap();
        let method = head
            .lines()
            .next()
            .and_then(|request| request.split_whitespace().nth(1))
            // the request target is `/method` or `/bot<token>/method`,
            // the long-poll's carrying a query
            .and_then(|target| target.rsplit('/').next())
            .unwrap_or_default()
            .split('?')
            .next()
            .unwrap_or_default()
            .to_string();
        let markdown =
            serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default()["rich_message"]
                ["markdown"]
                .as_str()
                .unwrap_or_default()
                .to_string();
        (method, markdown)
    }

    /// The Bot API, stand-in for: answers `getUpdates` with the `updates`
    /// array given and every send with `reply`, recording the method and
    /// markdown of every request it answers. Its replies carry no
    /// content-length: they end with the connection.
    async fn api(
        updates: &'static str,
        reply: &'static [u8],
    ) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (method, markdown) = read_request(&mut socket).await;
                let reply = match method.as_str() {
                    "getUpdates" => format!(
                        "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{{\"ok\":true,\"result\":{updates}}}"
                    )
                    .into_bytes(),
                    _ => reply.to_vec(),
                };
                socket.write_all(&reply).await.unwrap();
                recorded.lock().await.push((method, markdown));
            }
        });

        (url, seen)
    }

    /// A Bot API that accepts every send.
    async fn bot_api() -> (String, Arc<Mutex<Vec<(String, String)>>>) {
        api("[]", SEND_OK).await
    }

    // with time paused, `last_draft` never gets old: the only drafts that go
    // out are the ones a delivery clears, each previewing the message after it
    #[tokio::test(start_paused = true)]
    async fn every_draft_previews_the_message_that_follows_it() {
        let (url, seen) = bot_api().await;
        let mut channel = live_channel(&format!("http://{url}"));

        for event in [
            Outgoing::Reasoning("plan".into()),
            Outgoing::Text("first ".into()),
            Outgoing::Text("part".into()),
            Outgoing::ToolCall {
                id: "c1".into(),
                name: "run_bash".into(),
                args: "ls".into(),
            },
            Outgoing::ToolResult {
                id: "c1".into(),
                output: "out".into(),
            },
            Outgoing::Text("second".into()),
        ] {
            channel.send(event).await.unwrap();
        }
        channel.end_turn().await.unwrap();

        let sent = seen.lock().await;
        // a message goes out at every boundary, and the draft that follows each
        // one previews the message that follows it
        assert_eq!(
            *sent,
            [
                ("sendRichMessage".into(), details(false, "Thinking", "plan")),
                ("sendRichMessageDraft".into(), "first".into()),
                (
                    "sendRichMessage".into(),
                    ["first part".to_string(), tool("ls", "out").render(false),].join(BLOCK_SEP),
                ),
                ("sendRichMessageDraft".into(), "second".into()),
                ("sendRichMessage".into(), "second".into()),
            ]
        );
    }

    // a failed flush defers, not loses: the deferred message keeps its place
    // ahead of anything newer and goes out first once the API is back
    #[tokio::test]
    async fn an_undelivered_message_is_retried_before_the_next_one() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener); // nothing listens anymore: the first flush fails
        let mut channel = live_channel(&url);
        channel.draft_id = 7;

        channel.parts.push(text("first"));
        assert!(channel.flush().await.is_err());
        assert_eq!(channel.draft_id, 7, "no delivery cleared a draft");
        assert!(channel.last_draft.is_some());
        assert_eq!(channel.deferred, ["first".to_string()]);

        // the server comes back: the deferred message goes out before the new one
        let (live, seen) = bot_api().await;
        channel.bot_url = format!("http://{live}");
        channel.parts.push(text("second"));
        channel.flush().await.unwrap();

        assert_eq!(
            *seen.lock().await,
            [
                ("sendRichMessage".into(), "first".into()),
                ("sendRichMessage".into(), "second".into()),
            ]
        );
        assert_eq!(channel.draft_id, 8, "the delivery rotated the draft id");
        assert!(
            channel.last_draft.is_none(),
            "the next draft animates at once"
        );
    }

    // how a flush's failure reads decides what the run behind it may do: a
    // 429 is a promise of a second chance, so the whole run awaits its
    // retry, while a refusal the API will repeat drops only its own message
    // and lets the rest of the run go on
    #[tokio::test]
    async fn a_throttle_defers_the_whole_run_where_a_refusal_drops_only_its_message() {
        // two parts, each a block of its own, so one flush has two messages
        // to deliver and they can tell a deferred run from a dropped one
        let first = "x".repeat(RICH_LIMIT);
        let second = "y".repeat(RICH_LIMIT);

        let (url, seen) = api("[]", SEND_THROTTLED).await;
        let mut channel = live_channel(&format!("http://{url}"));
        channel.parts.push(Part::Text(first.clone()));
        channel.parts.push(Part::Text(second.clone()));
        assert!(channel.flush().await.is_err());
        // the throttled message was attempted, and nothing overtook it
        assert_eq!(
            *seen.lock().await,
            [("sendRichMessage".to_string(), first.clone())]
        );
        assert_eq!(
            channel.deferred,
            [first.clone(), second.clone()],
            "the whole run behind a throttled message awaits its retry"
        );

        let (url, seen) = api("[]", SEND_REJECTED).await;
        let mut channel = live_channel(&format!("http://{url}"));
        channel.parts.push(Part::Text(first.clone()));
        channel.parts.push(Part::Text(second.clone()));
        assert!(channel.flush().await.is_err());
        assert_eq!(
            *seen.lock().await,
            [
                ("sendRichMessage".to_string(), first.clone()),
                ("sendRichMessage".to_string(), second.clone()),
            ],
            "a refusal drops only its own message: the run behind it is still sent"
        );
        assert!(
            channel.deferred.is_empty(),
            "a refused message is dropped, not kept for a retry that can never succeed"
        );

        // the channel stays usable: the next flush delivers against a live API
        let (live, seen) = bot_api().await;
        channel.bot_url = format!("http://{live}");
        channel.parts.push(text("third"));
        channel.flush().await.unwrap();
        assert_eq!(
            *seen.lock().await,
            [("sendRichMessage".into(), "third".to_string())]
        );
    }

    // the ack of `/new` is a delivery too: it waits behind everything a
    // failed flush has deferred
    #[tokio::test]
    async fn the_new_command_acks_after_the_messages_it_deferred() {
        let (url, seen) = api(NEW_UPDATE, SEND_OK).await;
        let mut channel = live_channel(&format!("http://{url}"));
        // past the initial drain: the stand-in answers every getUpdates alike
        channel.offset = 1;
        channel.deferred.push("deferred".to_string());

        assert_eq!(
            channel.recv().await.unwrap(),
            None,
            "/new hangs the channel up"
        );
        assert_eq!(
            *seen.lock().await,
            [
                ("getUpdates".to_string(), String::new()),
                ("sendRichMessage".to_string(), "deferred".to_string()),
                ("sendRichMessage".to_string(), NEW_SESSION_ACK.to_string()),
            ]
        );
    }

    #[test]
    fn a_draft_previews_the_message_it_will_become() {
        let turn = || {
            vec![
                tool("{}", "out"),
                reasoning("why"),
                Part::Text("answer".into()),
            ]
        };

        assert_eq!(
            telegram(turn()).draft_preview(),
            pack(turn().iter().flat_map(Part::blocks)).join(BLOCK_SEP)
        );
    }

    #[tokio::test]
    async fn a_message_is_cut_where_a_text_part_begins() {
        // reasoning | text, tool, tool, reasoning, tool | text
        let messages = delivered(vec![
            reasoning("plan"),
            text("first"),
            tool("a", "out"),
            tool("b", "out"),
            reasoning("check"),
            tool("c", "out"),
            text("second"),
        ])
        .await;
        assert_eq!(
            messages,
            vec![
                details(false, "Thinking", "plan"),
                [
                    "first".to_string(),
                    tool("a", "out").render(false),
                    tool("b", "out").render(false),
                    details(false, "Thinking", "check"),
                    tool("c", "out").render(false),
                ]
                .join(BLOCK_SEP),
                "second".to_string(),
            ]
        );
    }

    #[test]
    fn a_message_never_outruns_its_tool_results() {
        // the assembly is over the limit, but the call is still awaiting its result
        let mut channel = telegram(vec![
            Part::Text("x".repeat(RICH_LIMIT)),
            Part::Tool {
                id: "c1".into(),
                name: "run_bash".into(),
                args: "ls".into(),
                output: None,
            },
        ]);
        assert!(!channel.opens_message(&Part::Compacting("done".into())));

        // the arrived result completes the call, so the now-complete message cuts
        channel.record_tool_result("c1", "out".into());
        assert!(channel.opens_message(&Part::Compacting("done".into())));

        // a result answering no open call belongs to no part
        channel.record_tool_result("c2", "out".into());
        assert_eq!(channel.parts.len(), 2);
    }

    #[test]
    fn a_blank_part_never_opens_a_message() {
        let channel = telegram(vec![tool("{}", "out")]);
        assert!(!channel.opens_message(&Part::Text(" ".into())));
        assert!(!channel.opens_message(&Part::Reasoning("\n".into())));
        assert!(!channel.opens_message(&Part::Compacting("".into())));
    }

    #[tokio::test]
    async fn a_streamed_chunk_never_opens_a_message() {
        assert_eq!(
            delivered(vec![text("a "), text("b"), reasoning("c "), reasoning("d")]).await,
            vec!["a b\n\n<details><summary>Thinking</summary>\nc d\n</details>"]
        );
    }

    #[tokio::test]
    async fn an_overlong_run_is_also_cut_between_its_other_parts() {
        let messages = delivered(vec![
            text("lead"),
            tool("{}", &big_body()),
            Part::Compacting("done".into()),
        ])
        .await;

        assert_fits(&messages);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0], "lead");
        assert_eq!(
            *messages.last().unwrap(),
            details(false, "Compacting", "done")
        );
        // cutting a turn loses nothing: the messages are its blocks, in order
        let blocks = [
            vec!["lead".to_string()],
            tool("{}", &big_body()).blocks(),
            vec![details(false, "Compacting", "done")],
        ]
        .concat();
        assert_eq!(messages.join(BLOCK_SEP), blocks.join(BLOCK_SEP));
    }
}
