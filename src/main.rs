mod tools;

use std::{
    env,
    io::{self, Write},
};

use anyhow::Result;
use futures::StreamExt;

use rig::{
    agent::AgentBuilder,
    message::ToolResultContent,
    prelude::*,
    providers::openai,
    streaming::{StreamedAssistantContent, StreamedUserContent},
};

const PREAMBLE: &str = "You are Johnny, a meticulous, concise, and consistent agent. You strive for symmetry and follow the principle of least action.";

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
        .tool(tools::read_path::ReadPath)
        .tool(tools::web_fetch::WebFetch)
        .tool(tools::web_search::WebSearch)
        .default_max_turns(10)
        .build();

    let mut history: Vec<Message> = Vec::new();
    let stdin = io::stdin();
    let mut line = String::new();

    loop {
        print!("> ");
        io::stdout().flush()?;

        line.clear();
        if stdin.read_line(&mut line)? == 0 {
            break; // EOF
        }
        let prompt = line.trim();
        if prompt.is_empty() {
            break;
        }

        let mut in_reasoning = false;
        let mut stream = agent.stream_chat(prompt, &history).await;
        while let Some(item) = stream.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(content)) => match content {
                    StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                        if !in_reasoning {
                            println!("<reasoning>");
                            in_reasoning = true;
                        }
                        print!("{reasoning}");
                        io::stdout().flush()?;
                    }
                    StreamedAssistantContent::Text(text) => {
                        if in_reasoning {
                            println!("\n</reasoning>\n");
                            in_reasoning = false;
                        }
                        print!("{}", text.text);
                        io::stdout().flush()?;
                    }
                    StreamedAssistantContent::ToolCall { tool_call, .. } => {
                        if in_reasoning {
                            println!("\n</reasoning>\n");
                            in_reasoning = false;
                        }
                        println!(
                            "\n<tool_call name=\"{}\" arguments=\"{}\">",
                            tool_call.function.name, tool_call.function.arguments
                        );
                        io::stdout().flush()?;
                    }
                    _ => {}
                },
                Ok(MultiTurnStreamItem::StreamUserItem(StreamedUserContent::ToolResult {
                    tool_result,
                    ..
                })) => {
                    println!(
                        "\n<tool_result>\n{}\n</tool_result>\n",
                        tool_result
                            .content
                            .iter()
                            .map(|item| match item {
                                ToolResultContent::Text(text) => text.text.clone(),
                                ToolResultContent::Json { value } => value.to_string(),
                                _ => "".to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    );
                    io::stdout().flush()?;
                }
                Ok(MultiTurnStreamItem::FinalResponse(response)) => {
                    history.extend(response.messages.unwrap_or_default());
                }
                Err(err) => eprintln!("\nerror: {err}"),
                _ => {}
            }
        }
        println!();
    }

    Ok(())
}
