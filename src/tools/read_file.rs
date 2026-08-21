use std::{fs, io};

use rig::tool::PortableTool;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ReadFileArgs {
    /// The path of the file to read.
    path: String,
}

pub struct ReadFile;

impl PortableTool for ReadFile {
    const NAME: &'static str = "read_file";

    type Args = ReadFileArgs;
    type Output = String;
    type Error = io::Error;

    fn description(&self) -> String {
        "Read the content of a file.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(ReadFileArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        fs::read_to_string(&args.path)
    }
}
