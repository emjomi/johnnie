use std::{collections::HashSet, fs};

use anyhow::{Context, Result, ensure};
use croner::Cron;
use serde::Deserialize;

use crate::tools::ToolName;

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
    pub enabled: bool,
    pub token: String,
    pub user_id: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Socket {
    pub enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channels {
    pub telegram: Telegram,
    pub socket: Socket,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub name: String,
    pub cron: Cron,
    pub prompt: String,
    pub tools: Vec<ToolName>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub provider: Provider,
    pub channels: Channels,
    pub preamble: String,
    pub jobs: Vec<Job>,
}

impl Config {
    pub fn load() -> Result<Self> {
        let raw = fs::read_to_string(CONFIG_PATH)
            .with_context(|| format!("failed to read {CONFIG_PATH}"))?;
        let config: Self =
            serde_json::from_str(&raw).with_context(|| format!("failed to parse {CONFIG_PATH}"))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        // a zero threshold would ask the model to summarize before every call
        ensure!(
            self.provider.model.context_size > 0,
            "{CONFIG_PATH}: model.context_size must be positive"
        );
        let mut names = HashSet::new();
        for job in &self.jobs {
            // the name doubles as the workspace dir under the private root,
            // so it must be a slug carrying no path syntax
            ensure!(
                !job.name.is_empty()
                    && job
                        .name
                        .bytes()
                        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_')),
                "{CONFIG_PATH}: job name '{}' must be a slug: lowercase letters, digits, '-' or '_'",
                job.name
            );
            ensure!(
                names.insert(&job.name),
                "{CONFIG_PATH}: duplicate job name '{}'",
                job.name
            );
            ensure!(
                !job.prompt.trim().is_empty(),
                "{CONFIG_PATH}: job '{}' must have a non-empty prompt",
                job.name
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(jobs: &str) -> Config {
        serde_json::from_str(&format!(
            r#"{{
                "provider": {{
                    "base_url": "u", "api_key": "k",
                    "model": {{ "name": "m", "context_size": 1 }}
                }},
                "channels": {{
                    "telegram": {{ "enabled": true, "token": "t", "user_id": 0 }},
                    "socket": {{ "enabled": true }}
                }},
                "preamble": "",
                "jobs": {jobs}
            }}"#
        ))
        .unwrap()
    }

    #[test]
    fn a_duplicate_job_name_is_a_config_error() {
        let jobs = r#"[
            { "name": "j", "cron": "* * * * *", "prompt": "test", "tools": [] },
            { "name": "j", "cron": "0 * * * *", "prompt": "test", "tools": [] }
        ]"#;
        let message = config(jobs).validate().unwrap_err().to_string();
        assert!(message.contains("duplicate"), "{message}");
    }

    #[test]
    fn a_job_name_must_be_a_slug() {
        for name in ["My Job", "a/b", ""] {
            let jobs = format!(
                r#"[{{ "name": "{name}", "cron": "* * * * *", "prompt": "test", "tools": [] }}]"#
            );
            let message = config(&jobs).validate().unwrap_err().to_string();
            assert!(message.contains("slug"), "{name}: {message}");
        }
    }

    #[test]
    fn an_empty_job_prompt_is_a_config_error() {
        for prompt in ["", "   "] {
            let jobs = format!(
                r#"[{{ "name": "j", "cron": "* * * * *", "prompt": "{prompt}", "tools": [] }}]"#
            );
            let message = config(&jobs).validate().unwrap_err().to_string();
            assert!(message.contains("non-empty prompt"), "{prompt}: {message}");
        }
    }

    #[test]
    fn distinct_slug_names_are_accepted() {
        let jobs = r#"[
            { "name": "a-b", "cron": "* * * * *", "prompt": "test", "tools": [] },
            { "name": "c_d1", "cron": "0 * * * *", "prompt": "test", "tools": [] }
        ]"#;
        config(jobs).validate().unwrap();
    }

    #[test]
    fn an_unparsable_cron_is_a_config_error() {
        let raw = r#"{ "name": "j", "cron": "not a cron", "prompt": "test", "tools": [] }"#;
        assert!(
            serde_json::from_str::<Job>(raw).is_err(),
            "the unparsable cron must not deserialize"
        );
    }

    #[test]
    fn a_cron_deserializes_into_its_schedule() {
        let raw = r#"{ "name": "j", "cron": "*/5 * * * *", "prompt": "test", "tools": [] }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert_eq!(job.cron.to_string(), "*/5 * * * *");
    }
}
