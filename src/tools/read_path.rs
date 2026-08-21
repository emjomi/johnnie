use std::{fs, io};

use rig::tool::PortableTool;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ReadPathArgs {
    /// The file or directory path to read.
    path: String,
}

pub struct ReadPath;

impl PortableTool for ReadPath {
    const NAME: &'static str = "read_path";

    type Args = ReadPathArgs;
    type Output = String;
    type Error = io::Error;

    fn description(&self) -> String {
        "Read the content of a file, or list the entries of a directory.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(ReadPathArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let metadata = fs::metadata(&args.path)?;

        Ok(if metadata.is_dir() {
            fs::read_dir(&args.path)?
                .filter_map(|entry| {
                    let entry = entry.ok()?;
                    let name = entry.file_name().to_string_lossy().to_string();
                    let suffix = if entry.file_type().ok()?.is_dir() {
                        "/"
                    } else {
                        ""
                    };
                    Some(format!("{name}{suffix}"))
                })
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            fs::read_to_string(&args.path)?
        })
    }
}
