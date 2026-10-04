mod channels;
mod compaction;
mod config;
mod jobs;
mod session;
mod tools;

use anyhow::Result;
use rig::providers::openai::OpenAIConfig;
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    channels::{socket, telegram},
    config::Config,
    session::Session,
    tools::ToolName,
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

    let config = Config::load()?;
    let context_size = config.provider.model.context_size;
    info!(
        "starting with model {}, context size {context_size}",
        config.provider.model.name
    );

    let client = OpenAIConfig::new(config.provider.api_key)
        .with_base_url(config.provider.base_url)
        .client();
    // `chat` pins the Chat Completions wire the OpenAI-compatible endpoints
    // this runs against expect, whatever the dialect's default completion route
    let model = client.chat(config.provider.model.name).erase();

    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(jobs::serve(
        config.jobs,
        model.clone(),
        context_size,
        config.preamble.clone(),
    ));
    if config.channels.telegram.enabled {
        let model = model.clone();
        let preamble = config.preamble.clone();
        tasks.spawn(telegram::serve(
            telegram::Telegram::new(
                &config.channels.telegram.token,
                config.channels.telegram.user_id,
            ),
            move |channel| {
                let model = model.clone();
                let preamble = preamble.clone();
                async move {
                    Session::new(
                        None,
                        model,
                        context_size,
                        channel,
                        &preamble,
                        ToolName::ALL,
                        0,
                    )?
                    .serve()
                    .await
                }
            },
        ));
    } else {
        info!("telegram channel is disabled");
    }
    if config.channels.socket.enabled {
        let preamble = config.preamble;
        tasks.spawn(socket::serve(move |channel| {
            let model = model.clone();
            let preamble = preamble.clone();
            async move {
                Session::new(
                    None,
                    model,
                    context_size,
                    channel,
                    &preamble,
                    ToolName::ALL,
                    0,
                )?
                .serve()
                .await
                .map(drop)
            }
        }));
    } else {
        info!("socket channel is disabled");
    }

    // the daemon ends with the first task that ends; dropping the set aborts the rest
    tasks
        .join_next()
        .await
        .expect("the scheduler is always in the set")??;

    Ok(())
}
