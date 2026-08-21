use std::env;
use std::io::{self, IsTerminal, Write};

use anyhow::Result;
use tokio::io::{AsyncBufReadExt, BufReader, Stdin};

use super::{Channel, Outgoing};

const REASONING: &str = "\x1b[2m";
const TOOL_CALL: &str = "\x1b[2;33m";
const TOOL_RESULT: &str = "\x1b[2;35m";
const RESET: &str = "\x1b[0m";

pub struct Cli {
    stdin: BufReader<Stdin>,
    in_reasoning: bool,
    color: bool,
}

impl Channel for Cli {
    async fn recv(&mut self) -> Result<Option<String>> {
        loop {
            print!("\n❯ ");
            io::stdout().flush()?;

            let mut line = String::new();
            if self.stdin.read_line(&mut line).await? == 0 {
                return Ok(None); // EOF
            }
            let text = line.trim().to_string();
            if !text.is_empty() {
                return Ok(Some(text));
            }
        }
    }

    async fn send(&mut self, event: Outgoing) -> Result<()> {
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
        io::stdout().flush()?;
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        if self.in_reasoning {
            self.close_reasoning();
        } else {
            println!();
        }
        Ok(())
    }
}

impl Cli {
    pub fn new() -> Self {
        Self {
            stdin: BufReader::new(tokio::io::stdin()),
            in_reasoning: false,
            color: io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none(),
        }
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
