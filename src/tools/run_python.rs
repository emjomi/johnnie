use monty::MontyRun;
use monty_types::{CompileOptions, MontyException, MontyObject, PrintWriter, ResourceTracker};
use rig::tool::PortableTool;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RunPythonArgs {
    /// The Python code to execute.
    code: String,
}

#[derive(Debug)]
pub enum RunPythonError {
    Python(MontyException),
    Join(tokio::task::JoinError),
}

impl std::fmt::Display for RunPythonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Python(err) => write!(f, "{err}"),
            Self::Join(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for RunPythonError {}

pub struct RunPython;

impl PortableTool for RunPython {
    const NAME: &'static str = "run_python";

    type Args = RunPythonArgs;
    type Output = String;
    type Error = RunPythonError;

    fn description(&self) -> String {
        "Execute Python code in a closed sandbox. \
         No access to the filesystem, environment, or network. \
         Returns printed output and the value of the last expression."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(RunPythonArgs)).expect("invalid schema")
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        tokio::task::spawn_blocking(move || {
            let runner = MontyRun::new(
                args.code,
                "run_python.py",
                vec![],
                CompileOptions::default(),
            )
            .map_err(Self::Error::Python)?;

            let mut output = String::new();
            let value = runner
                .run(
                    vec![],
                    ResourceTracker::default(),
                    PrintWriter::collect_string(&mut output),
                )
                .map_err(Self::Error::Python)?;

            Ok(match value {
                MontyObject::None => output,
                value if output.is_empty() => value.py_repr(),
                value => format!("{output}\n{}", value.py_repr()),
            })
        })
        .await
        .map_err(Self::Error::Join)?
    }
}
