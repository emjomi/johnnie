mod channels;
mod config;
mod jobs;
mod session;
#[cfg(test)]
mod test_utils;
mod tools;

use anyhow::Result;
use reqwest_middleware::ClientBuilder;
use reqwest_retry::{Jitter, RetryTransientMiddleware, policies::ExponentialBackoff};
use rig::providers::openai::OpenAIConfig;
use rig::rig_reqwest::ReqwestMiddlewareClient;
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    channels::{socket, telegram},
    config::Config,
    session::Session,
};

const HTTP_MAX_RETRIES: u32 = 3;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_timer(tracing_subscriber::fmt::time::LocalTime::rfc_3339())
                .with_ansi(false),
        )
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,johnnie=info")),
        )
        .init();

    let config = Config::load()?;
    let context_size = config.provider.model.context_size;
    let tools = config.tools;
    let allowed_hosts = config.allowed_hosts;
    info!(
        "starting with model {}, context size {context_size}",
        config.provider.model.name
    );

    let http_client = ClientBuilder::new(reqwest::Client::new())
        .with(RetryTransientMiddleware::new_with_policy(
            ExponentialBackoff::builder()
                .jitter(Jitter::Bounded)
                .build_with_max_retries(HTTP_MAX_RETRIES),
        ))
        .build();

    let client = OpenAIConfig::new(config.provider.api_key)
        .with_base_url(config.provider.base_url)
        .connect(ReqwestMiddlewareClient::from(http_client));
    // `chat` pins the Chat Completions wire the OpenAI-compatible endpoints here expect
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
        let tools = tools.clone();
        let allowed_hosts = allowed_hosts.clone();
        tasks.spawn(telegram::serve(
            telegram::Telegram::new(
                &config.channels.telegram.token,
                config.channels.telegram.user_id,
            ),
            move |channel| {
                let model = model.clone();
                let preamble = preamble.clone();
                let tools = tools.clone();
                let allowed_hosts = allowed_hosts.clone();
                async move {
                    Session::builder(
                        channel,
                        &preamble,
                        model,
                        context_size,
                        tools,
                        allowed_hosts,
                    )
                    .root()?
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
            let tools = tools.clone();
            let allowed_hosts = allowed_hosts.clone();
            async move {
                Session::builder(
                    channel,
                    &preamble,
                    model,
                    context_size,
                    tools,
                    allowed_hosts,
                )
                .root()?
                .serve()
                .await
                .map(drop)
            }
        }));
    } else {
        info!("socket channel is disabled");
    }

    // the daemon ends with the first task that ends, and dropping the set aborts the rest
    tasks
        .join_next()
        .await
        .expect("the scheduler is always in the set")??;

    Ok(())
}
