use std::fs;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

const CONFIG_PATH: &str = "config.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub name: String,
    pub context_size: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub base_url: String,
    pub api_key: String,
    pub model: Model,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telegram {
    pub token: String,
    pub user_id: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channels {
    pub telegram: Telegram,
}

/// The daemon's whole configuration, deserialized from `config.json`
/// in the working directory.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub provider: Provider,
    pub channels: Channels,
    pub preamble: String,
}

impl Config {
    pub fn load() -> Result<Self> {
        let raw = fs::read_to_string(CONFIG_PATH)
            .with_context(|| format!("failed to read {CONFIG_PATH}"))?;
        let config: Self =
            serde_json::from_str(&raw).with_context(|| format!("failed to parse {CONFIG_PATH}"))?;
        // a zero threshold would ask the model to summarize before every call
        ensure!(
            config.provider.model.context_size > 0,
            "{CONFIG_PATH}: model.context_size must be positive"
        );
        Ok(config)
    }
}
