mod channels;
mod compaction;
mod session;
mod tools;

use std::env;

use anyhow::{Context, Result, ensure};
use rig::{client::CompletionClient, providers::openai};
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    channels::{socket, telegram::Telegram},
    session::Session,
    tools::ToolName,
};

const PREAMBLE: &str = "You are Johnnie, a meticulous, concise, and consistent agent. You value uniformity and simplicity.";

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
    let context_size = env::var("CONTEXT_SIZE")?
        .parse()
        .context("CONTEXT_SIZE must be a token count")?;
    // a zero threshold would ask the model to summarize before every call
    ensure!(context_size > 0, "CONTEXT_SIZE must be positive");
    info!("starting with model {model_name}, context size {context_size}");

    let model = client.completion_model(model_name);

    let telegram = tokio::spawn({
        let model = model.clone();
        async move {
            Session::new(
                model,
                context_size,
                Telegram::new()?,
                PREAMBLE,
                ToolName::ALL,
                0,
                None,
            )
            .await?
            .serve()
            .await
            .map(drop)
        }
    });
    let accept = tokio::spawn(socket::serve(move |channel| {
        let model = model.clone();
        async move {
            Session::new(
                model,
                context_size,
                channel,
                PREAMBLE,
                ToolName::ALL,
                0,
                None,
            )
            .await?
            .serve()
            .await
            .map(drop)
        }
    }));

    tokio::select! {
        result = telegram => result??,
        result = accept => result??,
    }

    Ok(())
}
