use std::{
    env,
    io::{self, IsTerminal, Write},
};

use anyhow::{Context, Result};
use johnnie::{Outgoing, TURN_END, socket_path};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

const REASONING: &str = "\x1b[2m";
const TOOL_CALL: &str = "\x1b[2;33m";
const TOOL_RESULT: &str = "\x1b[2;35m";
const RESET: &str = "\x1b[0m";
const PROMPT: &str = "\n❯ ";

struct Renderer {
    in_reasoning: bool,
    color: bool,
}

impl Renderer {
    fn new() -> Self {
        Self {
            in_reasoning: false,
            color: io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none(),
        }
    }
    fn handle(&mut self, event: Outgoing) -> io::Result<()> {
        match event {
            Outgoing::Reasoning(chunk) => {
                if !self.in_reasoning {
                    println!();
                    self.in_reasoning = true;
                }
                print!("{}{chunk}{}", self.paint(REASONING), self.paint(RESET));
            }
            Outgoing::Text(chunk) => {
                self.close_reasoning();
                print!("{chunk}");
            }
            Outgoing::ToolCall { name, args } => {
                let closed = self.close_reasoning();
                let prefix = if closed { "" } else { "\n" };
                println!(
                    "{prefix}{}{name} {args}{}\n",
                    self.paint(TOOL_CALL),
                    self.paint(RESET)
                );
            }
            Outgoing::ToolResult { output } => {
                self.close_reasoning();
                println!("{}{output}{}", self.paint(TOOL_RESULT), self.paint(RESET));
            }
        }
        io::stdout().flush()
    }
    fn end_turn(&mut self) -> io::Result<()> {
        if self.in_reasoning {
            self.close_reasoning();
        } else {
            println!();
        }
        print!("{PROMPT}");
        io::stdout().flush()
    }
    fn close_reasoning(&mut self) -> bool {
        if self.in_reasoning {
            print!("\n\n");
            self.in_reasoning = false;
            true
        } else {
            false
        }
    }
    fn paint<'a>(&self, code: &'a str) -> &'a str {
        if self.color { code } else { "" }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let path = socket_path()?;
    let stream = UnixStream::connect(&path)
        .await
        .with_context(|| format!("no johnnie daemon at {}", path.display()))?;
    let (reader, mut writer) = stream.into_split();

    // stdin lives in its own task so input flows while main renders events
    tokio::spawn(async move {
        let mut stdin = BufReader::new(tokio::io::stdin());
        loop {
            let mut line = String::new();
            match stdin.read_line(&mut line).await {
                Ok(0) => std::process::exit(0), // stdin closed
                Ok(_) => {}
                Err(err) => {
                    eprintln!("johnnie-cli: {err:#}");
                    std::process::exit(1);
                }
            }
            // empty lines are skipped by the daemon's recv loop
            let text = line.trim();
            // a failed write only ever means the daemon is gone
            if writer
                .write_all(format!("{text}\n").as_bytes())
                .await
                .is_err()
            {
                eprintln!("johnnie-cli: connection closed");
                std::process::exit(1);
            }
        }
    });

    let mut renderer = Renderer::new();
    print!("{PROMPT}");
    io::stdout().flush()?;

    let mut reader = BufReader::new(reader);
    loop {
        let mut line = String::new();
        // any read failure means the daemon is gone, same as EOF
        if let Ok(0) | Err(_) = reader.read_line(&mut line).await {
            eprintln!("johnnie-cli: connection closed");
            std::process::exit(1);
        }
        if line.trim() == TURN_END {
            renderer.end_turn()?;
            continue;
        }
        match serde_json::from_str::<Outgoing>(&line) {
            Ok(event) => renderer.handle(event)?,
            Err(err) => {
                eprintln!("johnnie-cli: protocol error: {err:#}");
                std::process::exit(1);
            }
        }
    }
}
