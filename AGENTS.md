# AGENTS.md

## Project

Johnnie — a personal AI agent in Rust built on the `rig` framework. A daemon serves
the agent concurrently over two channels: Telegram (long polling, rich messages) and
per-connection sessions over a Unix socket. The `johnnie-cli` binary is a client
that talks to the daemon through that socket.

## Commands

- `cargo run` — start the daemon (requires `.env`; `bwrap` must be installed for `run_bash`)
- `cargo run --bin johnnie-cli` — interactive client for a running daemon
- `cargo clippy` — must pass with no warnings
- `cargo test` — in-module unit tests; no CI.

## Configuration

`.env` in the repo root (gitignored, loaded via `dotenv`):

| Variable | Purpose |
|---|---|
| `BASE_URL` | OpenAI-compatible API base URL |
| `API_KEY` | API key |
| `MODEL` | Model name |
| `TELEGRAM_TOKEN` | Bot token |
| `TELEGRAM_USER_ID` | The only user allowed to talk to the bot |
| `RUST_LOG` | Optional log-level filter for the daemon (default `info`) |

Neither binary takes arguments. The socket path is not configurable:
`/tmp/johnnie-<uid>/johnnie.sock` (`<uid>` is the owner of `HOME`);
`johnnie-cli` does not read `.env` — both binaries need only `HOME` from the
environment.

## Architecture

- `src/lib.rs` — the wire protocol shared by both binaries: the `Outgoing` event
  enum, and the `TURN_END` sentinel line (`null`, never a valid `Outgoing`) that
  marks the turn end; newline-delimited JSON over the socket. Also `root_path()`,
  `socket_path()` and `ensure_dir()` (create and lock a private dir, mode 0700 —
  used for the `/tmp/johnnie-<uid>` root and the session tmp dirs inside it).
- `src/main.rs` — the daemon: builds the OpenAI client once, then runs the Telegram
  `Session` and `socket::serve` as separate tokio tasks (one `Session` per socket
  connection; a client hanging up just ends its session, quietly). Designed to run under
  a supervisor (runit): logs go to stderr via `tracing` (plain, no ANSI) for `svlogd`.
- `src/session.rs` — `Session<C: Channel>`: one conversation over a channel with its own
  rig agent (preamble `PREAMBLE` + tools, max 100 turns), its own `Vec<Message>` history,
  and its own `run_bash` `/tmp` dir (`/tmp/johnnie-<uid>/<uuid>`, mode 0700,
  created on the first `run_bash` call, shared by all the session's commands).
  A tmp dir that outlives its session stays until the system
  sweeps `/tmp`. History and tmp clear together after 15 min of inactivity
  (`SESSION_IDLE_TIMEOUT`, measured from the end of the last turn).
  Every tool call is logged at `info` (name + arguments).
  A failed `end_turn` is logged and the loop continues — a channel that cannot
  deliver a turn must not take the daemon down.
- `src/channels.rs` — `Channel` trait (`recv`/`send`/`end_turn`); `send` is called
  for every streaming chunk; `end_turn` finalizes the turn.
- `src/channels/socket.rs` — the socket machinery behind `serve`: a private
  `bind` (locks the root via `johnnie::ensure_dir`, replaces any old socket,
  mode 0600, refuses a live listener)
  and an accept loop spawning one session task per connection (quiet on client
  hangup); the channel: input lines in, `Outgoing` JSON lines out, a `TURN_END`
  line at the end of each turn.
- `src/bin/johnnie-cli.rs` — the client: a dedicated task copies stdin lines to
  the socket while `main` reads and renders server events (ANSI colors,
  respects `NO_COLOR`); exits 0 on stdin EOF, 1 with "connection closed" when
  the daemon dies.
- `src/channels/telegram.rs` — Telegram channel: long-polls `getUpdates`, accepts
  private messages from `TELEGRAM_USER_ID` only. Streams progress as
  `sendRichMessageDraft` (throttled to 1/s), sends the final message via
  `sendRichMessage`. Consecutive text/reasoning chunks are merged; tool calls and
  results render as `<details>` blocks (an in-flight tool call is a bare summary
  line; the server rejects an empty `<details>`). The draft is a preview capped
  at 32768 chars (the Bot API rich message limit); a longer turn is delivered
  losslessly by `end_turn` as several consecutive `sendRichMessage` messages,
  split at block boundaries (a block that alone exceeds the limit is also split
  at line breaks).
  Note: `sendRichMessage*` are non-standard Bot API methods (custom fork).
- `src/tools.rs` — shared `COMMON_USER_AGENT` for web tools.
- `src/tools/*.rs` — one file per tool. Each tool is a unit struct implementing
  `rig::tool::PortableTool` (`run_bash` alone holds state: its session's tmp
  dir); the `Args` struct derives `Deserialize` +
  `schemars::JsonSchema`, and field doc comments become the schema descriptions.

### Tools

- `run_bash` — run a bash command via `bwrap` in a sandbox: whole filesystem
  read-only, the only writable place is the session's `/tmp` (persists across
  the whole session, see `src/session.rs`) which is also the cwd, no network,
  cleared env (only `PATH`, `TMPDIR=/tmp`, and the daemon's `HOME`); returns
  captured output plus the exit status or terminating signal on failure
- `web_fetch` — fetch a URL; HTML is converted to markdown with `dom_query`;
  a non-2xx response returns the status instead of the page
- `web_search` — DuckDuckGo HTML endpoint, returns numbered results;
  a non-2xx response returns the status

## Conventions

- Rust 2024, `tokio` async, `anyhow::Result` for errors.
- Non-fatal channel errors are logged with `tracing::warn!` and the loop continues;
  fatal ones propagate with `?`. The daemon initializes the subscriber in `main`
  (stderr, no ANSI, default level `info`, overridable via `RUST_LOG`); `johnnie-cli`
  prints its user-facing errors with `eprintln!` (no logging there).
- Telegram request URLs carry the bot token, so reqwest errors from them go through
  `without_url()` before they can reach the log.
- Commit messages: imperative, concise (e.g. "Add run_bash tool",
  "Implement simple cli chat session").

## Deployment

- `deploy.sh` — builds in release mode, (re)links the runit service
  `services/johnnie` into `~/.service`, links `johnnie-cli` from
  `target/release` into `~/.local/bin`, and restarts the service via `sv`.
- `services/johnnie/run` — runit run script; appends the daemon's output to
  `johnnie.log` in the service dir (gitignored, like `supervise/`).
