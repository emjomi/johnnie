mod channels;
mod session;
mod tools;

use std::env;

use anyhow::Result;
use rig::providers::openai;
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    channels::{socket, telegram::Telegram},
    session::Session,
};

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
    let model = env::var("MODEL")?;
    info!("starting with model {model}");

    let telegram =
        tokio::spawn(Session::new(client.clone(), model.clone(), Telegram::new()?)?.serve());
    let accept = tokio::spawn(socket::serve(move |channel| {
        let (client, model) = (client.clone(), model.clone());
        async move { Session::new(client, model, channel)?.serve().await }
    }));

    tokio::select! {
        result = telegram => result??,
        result = accept => result??,
    }

    Ok(())
}
