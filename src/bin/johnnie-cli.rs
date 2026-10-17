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
const TOOL_CALL: &str = "\x1b[1m";
const TOOL_RESULT: &str = "\x1b[2m";
const COMPACTING: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";
const CLEAR: &str = "\x1b[H\x1b[2J\x1b[3J";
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
                    self.in_reasoning = true;
                }
                print!("{}{chunk}{}", self.paint(REASONING), self.paint(RESET));
            }
            Outgoing::Text(chunk) => {
                self.close_reasoning();
                print!("{chunk}");
            }
            Outgoing::ToolCall { name, args, .. } => {
                self.close_reasoning();
                println!(
                    "{}{name} {args}{}\n",
                    self.paint(TOOL_CALL),
                    self.paint(RESET)
                );
            }
            Outgoing::ToolResult { output, .. } => {
                println!("{}{output}{}\n", self.paint(TOOL_RESULT), self.paint(RESET));
            }
            Outgoing::Compacting(summary) => {
                println!("{}{summary}{}\n", self.paint(COMPACTING), self.paint(RESET));
            }
        }
        io::stdout().flush()
    }
    fn end_turn(&mut self) -> io::Result<()> {
        print!("\n{PROMPT}");
        io::stdout().flush()
    }
    fn close_reasoning(&mut self) {
        if self.in_reasoning {
            println!();
            self.in_reasoning = false;
        }
    }
    fn paint<'a>(&self, code: &'a str) -> &'a str {
        if self.color { code } else { "" }
    }
}

/// Parses the arguments: `-p/--prompt <text>` is the optional first message,
/// `-h/--help` prints usage and exits, anything else is an error.
fn parse_args() -> Result<Option<String>> {
    let mut prompt = None;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-p" | "--prompt" => {
                if prompt.is_some() {
                    anyhow::bail!("duplicate flag {arg}");
                }
                let text = args
                    .next()
                    .with_context(|| format!("missing value for {arg}"))?;
                prompt = Some(text);
            }
            "-h" | "--help" => {
                println!("Usage: johnnie-cli [-p|--prompt <text>]");
                println!("\nSends messages to the running johnnie daemon; exits on Ctrl-D.");
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }
    // the socket protocol is line-based, so the first message must stay one line
    Ok(prompt
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|text| !text.is_empty()))
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("{err:?}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let prompt = parse_args()?;

    let path = socket_path()?;
    let stream = UnixStream::connect(&path)
        .await
        .with_context(|| format!("no johnnie daemon at {}", path.display()))?;
    let (reader, mut writer) = stream.into_split();

    // written before stdin takes the writer, so it is always the session's first message
    if let Some(text) = &prompt {
        // a failed write only ever means the daemon is gone
        if writer
            .write_all(format!("{text}\n").as_bytes())
            .await
            .is_err()
        {
            eprintln!("connection closed");
            std::process::exit(1);
        }
    }

    let mut renderer = Renderer::new();
    if io::stdout().is_terminal() {
        print!("{CLEAR}");
    }
    print!("{PROMPT}");
    if let Some(text) = &prompt {
        // echo the auto-sent message the way a typed one is echoed by the terminal
        println!("{text}\n");
    }
    io::stdout().flush()?;

    // spawned only after the echo is flushed, so its own prints never race it;
    // stdin lives in its own task so input flows while main renders events
    tokio::spawn(async move {
        let mut stdin = BufReader::new(tokio::io::stdin());
        loop {
            let mut line = String::new();
            match stdin.read_line(&mut line).await {
                Ok(0) => std::process::exit(0), // stdin closed
                Ok(_) => {}
                Err(err) => {
                    eprintln!("{err:#}");
                    std::process::exit(1);
                }
            }

            let text = line.trim();
            if !text.is_empty() {
                println!();
                let _ = io::stdout().flush();
            }

            if writer
                .write_all(format!("{text}\n").as_bytes())
                .await
                .is_err()
            {
                eprintln!("connection closed");
                std::process::exit(1);
            }
        }
    });

    let mut reader = BufReader::new(reader);
    loop {
        let mut line = String::new();
        // any read failure means the daemon is gone, same as EOF
        if let Ok(0) | Err(_) = reader.read_line(&mut line).await {
            eprintln!("connection closed");
            std::process::exit(1);
        }
        if line.trim() == TURN_END {
            renderer.end_turn()?;
            continue;
        }
        match serde_json::from_str::<Outgoing>(&line) {
            Ok(event) => renderer.handle(event)?,
            Err(err) => {
                eprintln!("protocol error ({err:#})");
                std::process::exit(1);
            }
        }
    }
}
