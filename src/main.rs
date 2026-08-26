mod channels;
mod tools;

use std::{
    env,
    time::{Duration, Instant},
};

use anyhow::Result;
use channels::{Channel, Outgoing, cli::Cli, telegram::Telegram};
use futures::StreamExt;
use rig::{
    agent::{Agent, AgentBuilder},
    completion::{CompletionModel, GetTokenUsage},
    message::ToolResultContent,
    prelude::*,
    providers::openai,
    streaming::{StreamedAssistantContent, StreamedUserContent},
};

const PREAMBLE: &str = "You are Johnnie, a meticulous, concise, and consistent agent. You value uniformity and simplicity. Your answers often carry a touch of deep, slightly dark humor, used sparingly and tastefully.";

const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

async fn run_session<M>(agent: Agent<M>, mut channel: impl Channel) -> Result<()>
where
    M: CompletionModel + 'static,
    M::StreamingResponse: GetTokenUsage,
{
    let mut history: Vec<Message> = Vec::new();
    let mut last_turn: Option<Instant> = None;

    loop {
        let Some(text) = channel.recv().await? else {
            break;
        };
        if last_turn.is_some_and(|time| time.elapsed() >= SESSION_IDLE_TIMEOUT) {
            history.clear();
        }

        let mut stream = agent.stream_chat(&text, &history).await;
        while let Some(item) = stream.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(content)) => match content {
                    StreamedAssistantContent::Text(text) => {
                        channel.send(Outgoing::Text(text.text)).await?;
                    }
                    StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                        channel.send(Outgoing::Reasoning(reasoning)).await?;
                    }
                    StreamedAssistantContent::ToolCall { tool_call, .. } => {
                        channel
                            .send(Outgoing::ToolCall {
                                name: tool_call.function.name,
                                args: tool_call.function.arguments.to_string(),
                            })
                            .await?;
                    }
                    _ => {}
                },
                Ok(MultiTurnStreamItem::StreamUserItem(StreamedUserContent::ToolResult {
                    tool_result,
                    ..
                })) => {
                    let output = tool_result
                        .content
                        .iter()
                        .map(|item| match item {
                            ToolResultContent::Text(text) => text.text.clone(),
                            ToolResultContent::Json { value } => value.to_string(),
                            _ => String::new(),
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    channel.send(Outgoing::ToolResult { output }).await?;
                }
                Ok(MultiTurnStreamItem::FinalResponse(response)) => {
                    history.extend(response.messages.unwrap_or_default());
                }
                Err(err) => eprintln!("\nerror: {err}"),
                _ => {}
            }
        }
        channel.flush().await?;
        last_turn = Some(Instant::now());
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv::dotenv()?;

    let client = openai::CompletionsClient::builder()
        .base_url(env::var("BASE_URL")?)
        .api_key(env::var("API_KEY")?)
        .build()?;
    let model = client.completion_model(env::var("MODEL")?);

    let agent = AgentBuilder::new(model)
        .preamble(PREAMBLE)
        .tool(tools::list_directory::ListDirectory)
        .tool(tools::read_file::ReadFile)
        .tool(tools::run_python::RunPython)
        .tool(tools::web_fetch::WebFetch)
        .tool(tools::web_search::WebSearch)
        .default_max_turns(10)
        .build();

    let telegram = tokio::spawn(run_session(agent.clone(), Telegram::new()?));
    let cli = tokio::spawn(run_session(agent, Cli::new()));

    let bot = telegram.await?;
    if cli.is_finished() {
        match cli.await {
            Ok(Err(err)) => eprintln!("cli: {err}"),
            Err(err) => eprintln!("cli: {err}"),
            Ok(Ok(())) => {}
        }
    }
    bot?;

    Ok(())
}
