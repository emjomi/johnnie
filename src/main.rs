mod channels;
mod tools;

use std::{
    env,
    time::{Duration, Instant},
};

use anyhow::Result;
use channels::{Channel, socket, telegram::Telegram};
use futures::StreamExt;
use johnnie::Outgoing;
use rig::{
    agent::{Agent, AgentBuilder},
    completion::{CompletionModel, GetTokenUsage},
    message::ToolResultContent,
    prelude::*,
    providers::openai,
    streaming::{StreamedAssistantContent, StreamedUserContent},
};
use tracing::{info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};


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
            info!("cleared history after idle timeout");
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
                Err(err) => warn!("turn failed ({err})"),
                _ => {}
            }
        }
        channel.end_turn().await?;
        last_turn = Some(Instant::now());
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv::dotenv()?;

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_timer(tracing_subscriber::fmt::time::LocalTime::rfc_3339()),
        )
        .with(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let client = openai::CompletionsClient::builder()
        .base_url(env::var("BASE_URL")?)
        .api_key(env::var("API_KEY")?)
        .build()?;
    let model_name = env::var("MODEL")?;
    let model = client.completion_model(model_name.clone());
    info!("starting with model {model_name}");

    let agent = AgentBuilder::new(model)
        .preamble(PREAMBLE)
        .tool(tools::run_bash::RunBash)
        .tool(tools::web_fetch::WebFetch)
        .tool(tools::web_search::WebSearch)
        .default_max_turns(100)
        .build();

    let telegram = tokio::spawn(run_session(agent.clone(), Telegram::new()?));
    let accept = tokio::spawn(socket::serve(move |channel| {
        run_session(agent.clone(), channel)
    }));

    tokio::select! {
        result = telegram => result??,
        result = accept => result??,
    }

    Ok(())
}
