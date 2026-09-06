use std::{
    env,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};

use johnnie::Outgoing;

use super::Channel;

const TELEGRAM_API_URL: &str = "https://api.telegram.org";

#[derive(Deserialize)]
struct User {
    id: u64,
}

#[derive(Deserialize)]
struct Chat {
    r#type: String,
}

#[derive(Deserialize)]
struct Message {
    from: Option<User>,
    chat: Chat,
    text: Option<String>,
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Response<T> {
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
    pub fn new() -> Result<Self> {
        let bot_url = format!("{TELEGRAM_API_URL}/bot{}", env::var("TELEGRAM_TOKEN")?);
        let user_id = env::var("TELEGRAM_USER_ID")?.parse()?;
        info!("ready for user {user_id}");

        Ok(Self {
            client: reqwest::Client::new(),
            bot_url,
            user_id,
            offset: 0,
            draft_id: 1,
            last_draft: None,
            parts: Vec::new(),
        })
    }
    async fn send_rich(&self, method: &str, draft_id: Option<u64>, markdown: &str) -> Result<()> {
        let mut body = json!({
            "chat_id": self.user_id,
            "rich_message": { "markdown": markdown },
        });
        if let Some(draft_id) = draft_id {
            body["draft_id"] = json!(draft_id);
        }
        // without_url: the bot token is in the request path and reqwest
        // embeds the URL in its errors
        let res: Response<serde_json::Value> = self
            .client
            .post(format!("{}/{method}", self.bot_url))
            .json(&body)
            .send()
            .await
            .map_err(|err| err.without_url())
            .context(format!("{method} request"))?
            .json()
            .await
            .map_err(|err| err.without_url())
            .context(format!("{method} body"))?;
        anyhow::ensure!(res.ok, "{method}: {}", res.description.unwrap_or_default());
        Ok(())
    }
    async fn draft(&mut self) {
        if self
            .last_draft
            .is_some_and(|time| time.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.last_draft = Some(Instant::now());
        if let Err(err) = self
            .send_rich(
                "sendRichMessageDraft",
                Some(self.draft_id),
                &self.render(true),
            )
            .await
        {
            warn!("draft failed ({err:#})");
        }
    }
    async fn get_updates(&self, timeout: u64) -> reqwest::Result<Vec<Update>> {
        // the bot token is in the request path: strip the URL so reqwest
        // errors can never carry it into logs
        async {
            let response: Response<Vec<Update>> = self
                .client
                .get(format!("{}/getUpdates", self.bot_url))
                .query(&[
                    ("offset", self.offset.to_string()),
                    ("limit", "100".to_string()),
                    ("timeout", timeout.to_string()),
                ])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            Ok(response.result.unwrap_or_default())
        }
        .await
        .map_err(|err: reqwest::Error| err.without_url())
    }
    async fn drain_updates(&mut self) {
        loop {
            let updates = match self.get_updates(0).await {
                Ok(updates) => updates,
                Err(err) => {
                    warn!("get_updates failed ({err})");
                    return;
                }
            };
            match updates.last() {
                Some(update) => self.offset = update.update_id + 1,
                None => return,
            }
        }
    }
    fn append(&mut self, part: Part) {
        let merged = if let Some(last) = self.parts.last_mut() {
            match (last, &part) {
                (Part::Text(text), Part::Text(chunk)) => {
                    text.push_str(chunk);
                    true
                }
                (Part::Reasoning(reasoning), Part::Reasoning(chunk)) => {
                    reasoning.push_str(chunk);
                    true
                }
                _ => false,
            }
        } else {
            false
        };
        if !merged {
            self.parts.push(part);
        }
    }
    fn record_tool_result(&mut self, output: String) {
        let matched = self.parts.iter_mut().find_map(|part| match part {
            Part::Tool { output: out, .. } if out.is_none() => Some(out),
            _ => None,
        });
        match matched {
            Some(out) => *out = Some(output),
            None => warn!("tool result without a matching tool call"),
        }
    }
    fn render(&self, draft: bool) -> String {
        let mut blocks = Vec::new();
        let last = self.parts.len().saturating_sub(1);
        for (i, part) in self.parts.iter().enumerate() {
            let open = draft && i == last && matches!(part, Part::Reasoning(_) | Part::Tool { .. });
            let open_attr = if open { " open" } else { "" };
            match part {
                Part::Text(text) => {
                    let text = text.trim();
                    if !text.is_empty() {
                        blocks.push(text.to_string());
                    }
                }
                Part::Reasoning(reasoning) => {
                    let reasoning = esc(&clip(reasoning.trim(), 8000));
                    if !reasoning.is_empty() {
                        blocks.push(format!(
                            "<details{open_attr}><summary>Reasoning</summary>\n{reasoning}\n</details>"
                        ));
                    }
                }
                Part::Tool { name, args, output } => {
                    let summary = format!("{} {}", esc(name), esc(&clip(args, 4000)));
                    let body = output
                        .as_deref()
                        .map(|output| esc(&clip(output.trim(), 4000)))
                        .unwrap_or_default();
                    blocks.push(format!(
                        "<details{open_attr}><summary>{summary}</summary>\n{body}\n</details>"
                    ));
                }
            }
        }
        blocks.join("\n\n")
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

fn is_fatal(err: &reqwest::Error) -> bool {
    err.status()
        .is_some_and(|status| status.is_client_error() && status != 429)
}

impl Channel for Telegram {
    async fn recv(&mut self) -> Result<Option<String>> {
        if self.offset == 0 {
            self.drain_updates().await;
        }

        loop {
            let updates = match self.get_updates(30).await {
                Ok(updates) => updates,
                Err(err) if is_fatal(&err) => return Err(err.into()),
                Err(err) => {
                    warn!("get_updates failed ({err})");
                    tokio::time::sleep(Duration::from_secs(3)).await;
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
                self.draft_id += 1;
                self.last_draft = None;
                return Ok(Some(text));
            }
        }
    }
    async fn send(&mut self, event: Outgoing) -> Result<()> {
        match event {
            Outgoing::Text(chunk) => self.append(Part::Text(chunk)),
            Outgoing::Reasoning(chunk) => self.append(Part::Reasoning(chunk)),
            Outgoing::ToolCall { name, args } => {
                self.parts.push(Part::Tool {
                    name,
                    args,
                    output: None,
                });
            }
            Outgoing::ToolResult { output } => self.record_tool_result(output),
        }
        self.draft().await;
        Ok(())
    }
    async fn end_turn(&mut self) -> Result<()> {
        let markdown = self.render(false);
        self.parts.clear();
        self.last_draft = None;
        if markdown.trim().is_empty() {
            return Ok(());
        }
        self.send_rich("sendRichMessage", None, &markdown).await
    }
}
