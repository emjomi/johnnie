use std::{collections::HashSet, env, fs, io, path::PathBuf};

use anyhow::{Context, Result, ensure};
use croner::Cron;
use jiff::Zoned;
use johnnie::{home, xdg_dir};
use serde::Deserialize;

use crate::tools::{EgressPolicy, ToolName};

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
    pub allowed_hosts: EgressPolicy,
    pub prompt: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub preamble: String,
    pub tools: Vec<ToolName>,
    pub allowed_hosts: EgressPolicy,
    pub provider: Provider,
    pub channels: Channels,
    #[serde(default)]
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
        // a zero context size would ask the model to summarize before every call
        ensure!(
            self.provider.model.context_size > 0,
            "model.context_size must be positive"
        );
        ensure_unique_tools(&self.tools, "top-level")?;
        let now = Zoned::now();
        let mut names = HashSet::new();
        for job in &self.jobs {
            // the name doubles as the session dir name, so it must carry no path syntax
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
            ensure_unique_tools(&job.tools, &format!("job '{}'", job.name))?;
            job.cron.find_next_occurrence(&now, true).with_context(|| {
                format!(
                    "job '{}' never fires with expression '{}'",
                    job.name, job.cron
                )
            })?;
        }
        Ok(())
    }
}

fn ensure_unique_tools(tools: &[ToolName], scope: &str) -> Result<()> {
    let mut seen = HashSet::new();
    for &tool in tools {
        ensure!(
            seen.insert(tool),
            "duplicate tool '{}' in {scope} tools",
            tool.as_str()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_CONFIG: &str = r#"preamble = ""
tools = ["read_file", "run_bash", "web_fetch", "web_search", "spawn_agent"]
allowed_hosts = ["pypi.org", "*.pythonhosted.org"]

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

[[jobs]]
name = "j"
cron = "* * * * *"
tools = []
prompt = "test"
allowed_hosts = ["crates.io", "127.0.0.1:9931"]
"#;

    fn fixture() -> toml::Value {
        toml::from_str(VALID_CONFIG).unwrap()
    }

    fn with_two_jobs() -> Config {
        let mut raw = fixture();
        let jobs = raw["jobs"].as_array_mut().unwrap();
        let mut second = jobs[0].clone();
        second["cron"] = "0 * * * *".into();
        jobs.push(second);
        raw.try_into().unwrap()
    }

    #[test]
    fn a_duplicate_job_name_is_a_config_error() {
        let message = with_two_jobs().validate().unwrap_err().to_string();
        assert!(message.contains("duplicate"), "{message}");
    }

    #[test]
    fn a_job_name_must_be_a_slug() {
        for name in ["My Job", "a/b", ""] {
            let mut config: Config = toml::from_str(VALID_CONFIG).unwrap();
            config.jobs[0].name = name.into();
            let message = config.validate().unwrap_err().to_string();
            assert!(message.contains("slug"), "{name}: {message}");
        }
    }

    #[test]
    fn an_empty_job_prompt_is_a_config_error() {
        for prompt in ["", "   "] {
            let mut config: Config = toml::from_str(VALID_CONFIG).unwrap();
            config.jobs[0].prompt = prompt.into();
            let message = config.validate().unwrap_err().to_string();
            assert!(message.contains("non-empty prompt"), "{prompt}: {message}");
        }
    }

    #[test]
    fn distinct_slug_names_are_accepted() {
        let mut config = with_two_jobs();
        config.jobs[0].name = "a-b".into();
        config.jobs[1].name = "c_d1".into();
        config.validate().unwrap();
    }

    #[test]
    fn empty_allowed_hosts_lists_are_valid() {
        let mut raw = fixture();
        raw["allowed_hosts"] = toml::Value::Array(vec![]);
        raw["jobs"][0]["allowed_hosts"] = toml::Value::Array(vec![]);
        raw.try_into::<Config>().unwrap().validate().unwrap();
    }

    #[test]
    fn top_level_allowed_hosts_is_required() {
        let mut raw = fixture();
        raw.as_table_mut().unwrap().remove("allowed_hosts").unwrap();
        assert!(raw.try_into::<Config>().is_err());
    }

    #[test]
    fn top_level_tools_is_required() {
        let mut raw = fixture();
        raw.as_table_mut().unwrap().remove("tools").unwrap();
        assert!(raw.try_into::<Config>().is_err());
    }

    #[test]
    fn a_config_may_omit_jobs() {
        let mut raw = fixture();
        raw.as_table_mut().unwrap().remove("jobs").unwrap();
        let config: Config = raw.try_into().unwrap();
        assert!(config.jobs.is_empty());
        config.validate().unwrap();
    }

    #[test]
    fn empty_top_level_tools_are_valid() {
        let mut raw = fixture();
        raw["tools"] = toml::Value::Array(vec![]);
        raw.try_into::<Config>().unwrap().validate().unwrap();
    }

    #[test]
    fn the_root_tools_and_job_tools_parse_to_their_own_lists() {
        let config: Config = toml::from_str(VALID_CONFIG).unwrap();
        assert_eq!(config.tools.len(), 5);
        assert!(config.jobs[0].tools.is_empty());
    }

    #[test]
    fn duplicate_tools_are_a_config_error() {
        let mut root = fixture();
        root["tools"] = vec!["read_file", "read_file"].into();
        let err = root.try_into::<Config>().unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("duplicate tool"), "{err}");

        let mut job = fixture();
        job["jobs"][0]["tools"] = vec!["web_search", "web_search"].into();
        let err = job.try_into::<Config>().unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("duplicate tool"), "{err}");
    }

    #[test]
    fn job_allowed_hosts_is_required() {
        let mut raw = fixture();
        raw["jobs"][0]
            .as_table_mut()
            .unwrap()
            .remove("allowed_hosts")
            .unwrap();
        assert!(raw.try_into::<Config>().is_err());
    }

    #[test]
    fn the_root_list_and_job_rules_parse_to_their_own_lists() {
        let config: Config = toml::from_str(VALID_CONFIG).unwrap();
        let root = &config.allowed_hosts;
        assert!(root.allows("pypi.org", 443));
        assert!(!root.allows("crates.io", 443));
        // a job's list is its own full policy; the root list plays no part in it
        let job = &config.jobs[0].allowed_hosts;
        assert!(job.allows("crates.io", 443));
        assert!(job.allows("127.0.0.1", 9931));
        assert!(!job.allows("pypi.org", 443));
    }

    #[test]
    fn a_broken_host_rule_is_a_config_error_on_load() {
        let mut raw = fixture();
        raw["allowed_hosts"] = vec!["exämple.org"].into();
        let config = raw.try_into::<Config>();
        assert!(config.is_err(), "a broken rule must stop the daemon");
    }

    #[test]
    fn a_job_rejects_an_unparsable_cron() {
        let mut raw = fixture()["jobs"][0].clone();
        raw["cron"] = "not a cron".into();
        assert!(raw.try_into::<Job>().is_err());
    }

    #[test]
    fn a_cron_deserializes_into_its_schedule() {
        let mut raw = fixture()["jobs"][0].clone();
        raw["cron"] = "*/5 * * * *".into();
        let job: Job = raw.try_into().unwrap();
        assert_eq!(job.cron.to_string(), "*/5 * * * *");
    }

    #[test]
    fn a_cron_that_never_fires_is_a_config_error() {
        let mut raw = fixture();
        raw["jobs"][0]["cron"] = "0 0 0 30 2 *".into();
        let err = raw.try_into::<Config>().unwrap().validate().unwrap_err();
        let message = err.to_string();
        assert!(message.contains("never fires"), "{message}");
        assert!(message.contains("30"), "{message}");
    }

    #[test]
    fn example_config_parses_and_validates() {
        let config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        config.validate().unwrap();
    }
}
