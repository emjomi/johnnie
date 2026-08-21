use std::{fs, io};

use rig::tool::PortableTool;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ListDirectoryArgs {
    /// The path of the directory to list.
    path: String,
}

pub struct ListDirectory;

impl PortableTool for ListDirectory {
    const NAME: &'static str = "list_directory";

    type Args = ListDirectoryArgs;
    type Output = String;
    type Error = io::Error;

    fn description(&self) -> String {
        "List the entries of a directory.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(ListDirectoryArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        Ok(fs::read_dir(&args.path)?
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
            .join("\n"))
    }
}
