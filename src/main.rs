use std::{
    env,
    io::{self, Write},
};

use anyhow::Result;
use futures::StreamExt;
use rig::{
    agent::AgentBuilder, prelude::*, providers::openai, streaming::StreamedAssistantContent,
};

const PREAMBLE: &str = "You are Johnnie, a helpfull assistant.";

#[tokio::main]
async fn main() -> Result<()> {
    dotenv::dotenv()?;

    let client = openai::CompletionsClient::builder()
        .base_url(env::var("BASE_URL")?)
        .api_key(env::var("API_KEY")?)
        .build()?;
    let model = client.completion_model(env::var("MODEL")?);

    let agent = AgentBuilder::new(model).preamble(PREAMBLE).build();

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

        print!("#> ");
        io::stdout().flush()?;

        let mut stream = agent.stream_chat(prompt, &history).await;
        while let Some(item) = stream.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(StreamedAssistantContent::Text(
                    text,
                ))) => {
                    print!("{}", text.text);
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
