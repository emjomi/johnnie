# AGENTS.md

## Project

Johnnie — a personal AI agent in Rust built on the `rig` framework. One agent runs
concurrently over two channels: an interactive CLI (stdin/stdout) and Telegram
(long polling, rich messages).

## Commands

- `cargo run` — start the agent (requires `.env`; `bwrap` must be installed for `run_bash`)
- `cargo clippy` — must pass with no warnings
- No tests or CI.

## Configuration

`.env` in the repo root (gitignored, loaded via `dotenv`):

| Variable | Purpose |
|---|---|
| `BASE_URL` | OpenAI-compatible API base URL |
| `API_KEY` | API key |
| `MODEL` | Model name |
| `TELEGRAM_TOKEN` | Bot token |
| `TELEGRAM_USER_ID` | The only user allowed to talk to the bot |

## Architecture

- `src/main.rs` — builds the rig agent (preamble `PREAMBLE` + tools, max 100 turns)
  and runs `run_session` for each channel as a separate tokio task. Session history
  is a per-session `Vec<Message>`, auto-cleared after 15 min of inactivity
  (`SESSION_IDLE_TIMEOUT`, measured from the end of the last turn).
- `src/channels.rs` — `Channel` trait (`recv`/`send`/`flush`) and the `Outgoing`
  event enum: `Text`, `Reasoning`, `ToolCall`, `ToolResult`. `send` is called for
  every streaming chunk; `flush` finalizes the turn.
- `src/channels/cli.rs` — terminal channel; ANSI colors, respects `NO_COLOR`.
- `src/channels/telegram.rs` — Telegram channel: long-polls `getUpdates`, accepts
  private messages from `TELEGRAM_USER_ID` only. Streams progress as
  `sendRichMessageDraft` (throttled to 1/s), sends the final message via
  `sendRichMessage`. Consecutive text/reasoning chunks are merged; tool calls and
  results render as `<details>` blocks. Note: `sendRichMessage*` are non-standard
  Bot API methods (custom fork).
- `src/tools.rs` — shared `COMMON_USER_AGENT` for web tools.
- `src/tools/*.rs` — one file per tool. Each tool is a unit struct implementing
  `rig::tool::PortableTool`; the `Args` struct derives `Deserialize` +
  `schemars::JsonSchema`, and field doc comments become the schema descriptions.

### Tools

- `run_bash` — run a bash command via `bwrap` in a sandbox: whole filesystem
  read-only, the only writable place is a fresh tmpfs `/tmp` (discarded after
  each command) which is also the cwd, no network, cleared env (only
  `PATH`/`HOME`/`TMPDIR`); returns captured output plus the exit status or
  terminating signal on failure
- `web_fetch` — fetch a URL; HTML is converted to markdown with `dom_query`;
  a non-2xx response returns the status instead of the page
- `web_search` — DuckDuckGo HTML endpoint, returns numbered results;
  a non-2xx response returns the status

## Conventions

- Rust 2024, `tokio` async, `anyhow::Result` for errors.
- Non-fatal channel errors are logged with `eprintln!` and the loop continues;
  fatal ones propagate with `?`.
- Commit messages: imperative, concise (e.g. "Add run_bash tool",
  "Implement simple cli chat session").
