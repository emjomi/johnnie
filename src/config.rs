use std::{collections::HashSet, env, fs, io, path::PathBuf};

use anyhow::{Context, Result, ensure};
use croner::Cron;
use johnnie::{home, xdg_dir};
use serde::Deserialize;

use crate::tools::ToolName;

/// The daemon's config: `johnnie/config.toml` under `$XDG_CONFIG_HOME`
/// (else `$HOME/.config`) — config is what the config home is for.
pub fn config_path() -> io::Result<PathBuf> {
    let config = match xdg_dir(env::var_os("XDG_CONFIG_HOME")) {
        Some(config) => config,
        None => home()?.join(".config"),
    };
    Ok(config.join("johnnie").join("config.toml"))
}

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
    pub tools: Vec<ToolName>,
    pub prompt: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub preamble: String,
    pub provider: Provider,
    pub channels: Channels,
    pub jobs: Vec<Job>,
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_path()?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let config: Self =
            toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))?;
        config
            .validate()
            .with_context(|| format!("invalid config {}", path.display()))?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        // a zero threshold would ask the model to summarize before every call
        ensure!(
            self.provider.model.context_size > 0,
            "model.context_size must be positive"
        );
        let mut names = HashSet::new();
        for job in &self.jobs {
            // the name doubles as the session dir under the sessions root,
            // so it must be a slug carrying no path syntax
            ensure!(
                !job.name.is_empty()
                    && job
                        .name
                        .bytes()
                        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_')),
                "job name '{}' must be a slug: lowercase letters, digits, '-' or '_'",
                job.name
            );
            ensure!(names.insert(&job.name), "duplicate job name '{}'", job.name);
            ensure!(
                !job.prompt.trim().is_empty(),
                "job '{}' must have a non-empty prompt",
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
        toml::from_str(&format!(
            r#"preamble = ""

[provider]
base_url = "u"
api_key = "k"

[provider.model]
name = "m"
context_size = 1

[channels.telegram]
enabled = true
token = "t"
user_id = 0

[channels.socket]
enabled = true

{jobs}
"#
        ))
        .unwrap()
    }

    fn job(name: &str, cron: &str, prompt: &str) -> String {
        format!(
            r#"[[jobs]]
name = "{name}"
cron = "{cron}"
tools = []
prompt = "{prompt}"
"#
        )
    }

    #[test]
    fn a_duplicate_job_name_is_a_config_error() {
        let jobs = format!(
            "{}{}",
            job("j", "* * * * *", "test"),
            job("j", "0 * * * *", "test")
        );
        let message = config(&jobs).validate().unwrap_err().to_string();
        assert!(message.contains("duplicate"), "{message}");
    }

    #[test]
    fn a_job_name_must_be_a_slug() {
        for name in ["My Job", "a/b", ""] {
            let message = config(&job(name, "* * * * *", "test"))
                .validate()
                .unwrap_err()
                .to_string();
            assert!(message.contains("slug"), "{name}: {message}");
        }
    }

    #[test]
    fn an_empty_job_prompt_is_a_config_error() {
        for prompt in ["", "   "] {
            let message = config(&job("j", "* * * * *", prompt))
                .validate()
                .unwrap_err()
                .to_string();
            assert!(message.contains("non-empty prompt"), "{prompt}: {message}");
        }
    }

    #[test]
    fn distinct_slug_names_are_accepted() {
        let jobs = format!(
            "{}{}",
            job("a-b", "* * * * *", "test"),
            job("c_d1", "0 * * * *", "test")
        );
        config(&jobs).validate().unwrap();
    }

    #[test]
    fn an_unparsable_cron_is_a_config_error() {
        let raw = r#"name = "j"
cron = "not a cron"
tools = []
prompt = "test""#;
        assert!(
            toml::from_str::<Job>(raw).is_err(),
            "the unparsable cron must not deserialize"
        );
    }

    #[test]
    fn a_cron_deserializes_into_its_schedule() {
        let raw = r#"name = "j"
cron = "*/5 * * * *"
tools = []
prompt = "test""#;
        let job: Job = toml::from_str(raw).unwrap();
        assert_eq!(job.cron.to_string(), "*/5 * * * *");
    }
}
