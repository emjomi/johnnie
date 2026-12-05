use std::{
    cell::RefCell,
    env,
    io::{self, IsTerminal, Write},
    process::ExitCode,
};

use anyhow::{Context, Result};
use johnnie::{Outgoing, TURN_END, socket_path};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixStream, unix::OwnedWriteHalf},
};

const REASONING: &str = "\x1b[2m";
const TOOL_CALL: &str = "\x1b[1m";
const TOOL_RESULT: &str = "\x1b[2m";
const COMPACTING: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";
const CLEAR: &str = "\x1b[H\x1b[2J\x1b[3J";
const PROMPT: &str = "❯ ";

#[derive(PartialEq, Eq)]
enum Block {
    None,
    Reasoning,
    Text,
}

struct Renderer {
    block: Block,
    newlines: u8,
    color: bool,
    in_turn: bool,
}

impl Renderer {
    fn new() -> Self {
        Self {
            block: Block::None,
            newlines: 2,
            color: io::stdout().is_terminal()
                && env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
            in_turn: false,
        }
    }
    fn handle(&mut self, event: Outgoing) -> io::Result<()> {
        match event {
            Outgoing::Reasoning(chunk) if !chunk.is_empty() => {
                self.switch(Block::Reasoning)?;
                write!(
                    io::stdout(),
                    "{}{chunk}{}",
                    self.paint(REASONING),
                    self.paint(RESET)
                )?;
                self.track(&chunk);
            }
            Outgoing::Text(chunk) if !chunk.is_empty() => {
                self.switch(Block::Text)?;
                write!(io::stdout(), "{chunk}")?;
                self.track(&chunk);
            }
            Outgoing::Reasoning(_) | Outgoing::Text(_) => return Ok(()),
            Outgoing::ToolCall { name, args, .. } => {
                self.print_block(TOOL_CALL, &format!("{name} {args}"))?;
            }
            Outgoing::ToolResult { output, .. } => {
                self.print_block(TOOL_RESULT, &output)?;
            }
            Outgoing::Compacting(summary) => {
                self.print_block(COMPACTING, &summary)?;
            }
        }
        io::stdout().flush()
    }
    fn print_block(&mut self, style: &str, text: &str) -> io::Result<()> {
        let text = text.trim_end_matches('\n');
        if text.is_empty() {
            return Ok(());
        }
        self.switch(Block::None)?;
        writeln!(
            io::stdout(),
            "{}{text}{}\n",
            self.paint(style),
            self.paint(RESET)
        )?;
        self.newlines = 2;
        Ok(())
    }
    fn prompt(&mut self) -> io::Result<()> {
        write!(io::stdout(), "{PROMPT}")?;
        self.block = Block::None;
        self.newlines = 0;
        self.in_turn = false;
        io::stdout().flush()
    }
    fn reprompt(&mut self) -> io::Result<()> {
        if !self.in_turn {
            self.prompt()?;
        }
        Ok(())
    }
    fn echo_prompt(&mut self, text: &str) -> io::Result<()> {
        writeln!(io::stdout(), "{PROMPT}{text}")?;
        self.finish_input()
    }
    fn finish_input(&mut self) -> io::Result<()> {
        writeln!(io::stdout())?;
        self.block = Block::None;
        self.newlines = 2;
        self.in_turn = true;
        io::stdout().flush()
    }
    fn finish_line(&mut self) -> io::Result<()> {
        if self.newlines == 0 {
            writeln!(io::stdout())?;
            self.newlines = 1;
        }
        io::stdout().flush()
    }
    fn end_turn(&mut self) -> io::Result<()> {
        self.switch(Block::None)?;
        self.prompt()
    }
    fn switch(&mut self, next: Block) -> io::Result<()> {
        if next == Block::None || self.block != next {
            while self.newlines < 2 {
                writeln!(io::stdout())?;
                self.newlines += 1;
            }
            self.block = next;
        }
        Ok(())
    }
    fn track(&mut self, chunk: &str) {
        for b in chunk.bytes() {
            self.newlines = if b == b'\n' {
                (self.newlines + 1).min(2)
            } else {
                0
            };
        }
    }
    fn paint<'a>(&self, code: &'a str) -> &'a str {
        if self.color { code } else { "" }
    }
}

enum Action {
    Help,
    Run(Option<String>),
}

fn parse_args() -> Result<Action> {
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
                return Ok(Action::Help);
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }
    // the socket protocol is line-based, so the first message must stay one line
    let prompt = prompt
        .map(|text| {
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            anyhow::ensure!(!text.is_empty(), "empty prompt");
            Ok(text)
        })
        .transpose()?;
    Ok(Action::Run(prompt))
}

#[tokio::main]
async fn main() -> ExitCode {
    if let Err(err) = run().await {
        eprintln!("{err:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn send_line(writer: &mut OwnedWriteHalf, text: &str) -> Result<()> {
    if writer
        .write_all(format!("{text}\n").as_bytes())
        .await
        .is_err()
    {
        anyhow::bail!("connection closed");
    }
    Ok(())
}

async fn run() -> Result<()> {
    let Action::Run(prompt) = parse_args()? else {
        return Ok(());
    };
    if !io::stdin().is_terminal() {
        anyhow::bail!("requires an interactive terminal");
    }

    let path = socket_path()?;
    let stream = UnixStream::connect(&path)
        .await
        .with_context(|| format!("no johnnie daemon at {}", path.display()))?;
    let (reader, mut writer) = stream.into_split();

    // sent before write_loop starts, so it is always the session's first message
    if let Some(text) = &prompt {
        send_line(&mut writer, text).await?;
    }

    let mut renderer = Renderer::new();
    if io::stdout().is_terminal() {
        write!(io::stdout(), "{CLEAR}")?;
    }
    writeln!(io::stdout())?;
    if let Some(text) = &prompt {
        renderer.echo_prompt(text)?;
    } else {
        renderer.prompt()?;
    }

    // read stdin on an OS thread so a blocked read never stalls tokio runtime shutdown
    let (tx, mut rx) = tokio::sync::mpsc::channel::<io::Result<String>>(1);
    std::thread::spawn(move || {
        for line in io::stdin().lines() {
            if tx.blocking_send(line).is_err() {
                break;
            }
        }
    });

    let renderer = RefCell::new(renderer);

    let write_loop = async {
        while let Some(line) = rx.recv().await {
            let line = line?;
            let text = line.trim();
            if text.is_empty() {
                renderer.borrow_mut().reprompt()?;
                continue;
            }
            renderer.borrow_mut().finish_input()?;

            send_line(&mut writer, text).await?;
        }
        renderer.borrow_mut().finish_line()?;
        Ok(())
    };

    let mut reader = BufReader::new(reader);
    let read_loop = async {
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line).await {
                Ok(0) => anyhow::bail!("connection closed"),
                Ok(_) if !line.ends_with('\n') => anyhow::bail!("connection closed"),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                    anyhow::bail!("protocol error ({err:#})");
                }
                Err(_) => anyhow::bail!("connection closed"),
            }
            if line.trim() == TURN_END {
                renderer.borrow_mut().end_turn()?;
                continue;
            }
            let event: Outgoing = serde_json::from_str(&line)
                .map_err(|err| anyhow::anyhow!("protocol error ({err:#})"))?;
            renderer.borrow_mut().handle(event)?;
        }
    };

    let result = tokio::select! {
        result = write_loop => result,
        result = read_loop => result,
    };
    if result.is_err() {
        let _ = renderer.borrow_mut().finish_line();
    }
    result
}
