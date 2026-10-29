# AGENTS.md

## Project

Johnnie — a personal AI agent in Rust built on the `rig` framework. A daemon serves
the agent concurrently over two channels: Telegram (long polling, rich messages) and
per-connection sessions over a Unix socket, and fires cron-scheduled autonomous jobs.
The `johnnie-cli` binary is a client that talks to the daemon through that socket.
Every message a session finishes — in root, job and subagent sessions alike — is
appended as one JSON line to the session log of its root session's dir under the
XDG state home.

## Commands

- `cargo run` — start the daemon (requires `config.toml`; `bwrap` must be installed for `run_bash`)
- `cargo run --bin johnnie-cli` — interactive client for a running daemon
- `cargo clippy` — must pass with no warnings
- `cargo test` — in-module unit tests (`src/session/compaction.rs` drives rig's
  `MockCompletionModel`, behind rig's `test-utils` feature); no CI.

## Configuration

`config.toml` lives in `$XDG_CONFIG_HOME/johnnie` (fallback `~/.config/johnnie`;
every section and field is listed below), read once at startup — a missing,
unparsable, or zero-`context_size` config stops the daemon:

| Section | Fields | Purpose |
|---|---|---|
| `preamble` | | the agent's system prompt |
| `provider` | `base_url`, `api_key`, `model.name`, `model.context_size` | OpenAI-compatible endpoint (normally a local `llama.cpp`), key, and model; the context size is what compaction is timed off |
| `channels.telegram` | `enabled`, `token`, `user_id` | Bot token; the only user allowed to talk to the bot |
| `channels.socket` | `enabled` | the Unix-socket channel `johnnie-cli` talks to |
| `jobs` | `name`, `cron`, `tools`, `prompt` | scheduled tasks — the section is required, possibly empty: unique slug name (lowercase letters, digits, `-`, `_`; doubles as the session dir name), a croner expression (the 5 standard Unix fields, or 6 with seconds first; local time), its toolset, and the non-empty prompt of each run |

`enabled` is required of every channel: one switched off is never started (the
bot is not polled, the socket is not bound), so with both switched off the daemon
runs only its `jobs`.

`.env` in the repo root (gitignored, loaded via `dotenv`) keeps only environment
variables: `RUST_LOG` (log-level filter; `.env` ships `warn,johnnie=info`),
`HTTPS_PROXY` / `HTTP_PROXY`, and `NO_PROXY` (`127.0.0.1,localhost` — without it
the completion to the local endpoint would leave through the external
proxy).

The daemon takes no arguments; `johnnie-cli` accepts `-p/--prompt <text>`, which
starts the interactive session with that message already sent as its first turn.
The socket is `/run/user/<uid>/johnnie.sock` (`<uid>` is the owner of `HOME`),
sessions live in `~/.local/state/johnnie/sessions` — one dir per root session
(`sessions/<id>/`) and per job (`sessions/<slug>/`), each holding the `transcript.jsonl`
the whole delegation tree logs to and the `workspace/` its `run_bash` writes — and
the config in `~/.config/johnnie/config.toml` — all three are the XDG fallbacks,
used when `$XDG_RUNTIME_DIR` / `$XDG_STATE_HOME` / `$XDG_CONFIG_HOME` are
unset, empty or relative (per the spec, only an absolute value counts as set).
`johnnie-cli` does not read `.env` — it needs only `HOME` from the
environment, so it works from any directory; the daemon keeps reading `.env`
via `dotenv`, which walks up from its working directory (runit runs it in
the repo root itself, so it finds the `.env` right there).

## Architecture

- `src/lib.rs` — the wire protocol shared by both binaries: the `Outgoing` event
  enum, and the `TURN_END` sentinel line (`null`, never a valid `Outgoing`) that
  marks the turn end; newline-delimited JSON over the socket. Also the XDG
  fallbacks both binaries resolve: `xdg_dir()` (an XDG basedir value counts as set
  only when absolute), `home()` (`$HOME` as a `PathBuf` — callers only stat it or
  pass it to the sandbox), `runtime_path()`
  (the XDG runtime dir: `$XDG_RUNTIME_DIR`, `/run/user/<uid>` by default — `<uid>`
  is the owner of `$HOME`) and `socket_path()` (the socket inside it). The rest of
  the paths are resolved where they are used: the session dir by `session_path()`
  (`src/session.rs`), the config file by `config_path()` (`src/config.rs`), a dir's
  `transcript.jsonl` and `workspace/` by `Session::transcript` and
  `SessionFacts::workspace`.
- `src/config.rs` — `Config`: the daemon's whole configuration, deserialized from
  `config_path()` (`preamble`, `provider`, `channels`, `jobs`).
- `src/main.rs` — the daemon: loads the `Config` and builds the OpenAI client from it — on a
  `reqwest-middleware` client with `reqwest-retry`'s `RetryTransientMiddleware` (bounded-jitter
  exponential backoff, 3 retries), because rig never retries a completion itself: a transient
  provider failure (a connect through a dead proxy, a 429, a 5xx before the stream starts) is
  re-issued at the HTTP layer, and only a turn that fails through every attempt reaches the
  session. The client carries no request timeout (a streamed turn may legitimately run for
  minutes). The web tools' `WEB_CLIENT` and the Telegram channel keep their own,
  deliberately retry-free error handling (see `src/tools.rs`, `src/channels/telegram.rs`).
  It then runs
  the `jobs` scheduler and the enabled channels as tasks in one `JoinSet` (a channel whose
  `enabled` is false is not started at all), ending the daemon as soon as one task ends —
  dropping the set aborts the rest. Both channel modules loop a `Session` factory (one
  `Session` per socket connection, a client hanging up just ends its session, quietly; `/new`
  ends the Telegram session and a fresh one is made over the same channel). Designed to run
  under a supervisor (runit): logs go to stderr via `tracing` (plain, no ANSI) for `svlogd`.
- `src/session.rs` — `Session<C: Channel>`: one conversation over a channel with its own
  rig agent (max 1000 turns), its own `Vec<Message>` history,
  and a dir (`sessions/<id>` for a root, `sessions/<slug>` for a job) holding
  its `transcript.jsonl` log and its `workspace/` (the latter created on the first
  `run_bash` call, where `run_bash` runs, shared by the session's subagents).
  A subagent's dir is its parent's, so a whole delegation tree logs to one
  file. The dir outlives the session — nothing deletes it (the very reason it
  lives under the XDG state home rather than in `/tmp`).
  A `Session` is built only by `Session::builder(channel, preamble, model,
  context_size, IntoIterator<Item = ToolName>)` plus exactly one terminal
  origin method on the builder, which consumes it and yields the `Session`:
  `root()` (a fresh `id: Uuid`, `parent_id: None`, the dir derives from the
  id, depth `0` — the socket and Telegram sessions; `/new`
  then starts a fresh root, like a reconnecting socket client does),
  `named(name)` (a job: a fresh id with no parent; the job's slug is only the
  dir's name, never its id — every run of the job shares that one dir and
  log), `spawned_by(parent_id, parent_depth,
  dir)` (a subagent: a fresh id, `parent_id` — the parent's, the
  dir is the parent's, depth `parent_depth + 1`). An origin is
  terminal, so origins cannot be combined and none can be skipped (there is
  no `build()` to call). A session's identity is `id: Uuid` plus
  `parent_id: Option<Uuid>` — the delegation tree as typed links; both key
  `serve`'s span and the session's lines in its root's log (see `src/session/recorder.rs`).
  `depth` is the session's generation (`0` is the daemon's own).
  The daemon's top-level sessions pass
  the config's `preamble` + `ToolName::ALL`, a subagent is a session built from inside a
  tool over the one-turn `Oneshot` channel one generation below its parent. Its context is compacted by the `Compactor` hook — see `src/session/compaction.rs`.
  A call whose arguments were not a JSON object is not run — rig answers the model with
  invalid-arguments feedback — and the session shows its raw arguments.
  A failed `end_turn` is logged and the loop continues — a channel that cannot
  deliver a turn must not take the daemon down.
- `src/session/recorder.rs` — the session log (a `Session` submodule): every message every session finishes
  (roots, jobs and subagents alike), one JSON line each, appended to the
  `transcript.jsonl` of the session's dir as the
  turn that finished them settles — so a turn reaches the log whole or not at
  all. A subagent logs to its root's file, and all of a job's runs share
  `sessions/<slug>/transcript.jsonl`, the `session` field telling the runs
  apart. A
  settled turn archives rig's own `Message`s of its run (a tool call carries
  its arguments, raw text included when they were not a JSON object; a tool
  result the output it answered with; an assistant turn its reasoning blocks)
  with the in-force `compaction` line at the exact cut that summary made; a
  turn that never settled archives only the summary in force (the one
  `Summary::resumed` resumes from) and a `turn_failed` line with the error —
  the same line a settled turn that could not be delivered appends after its
  messages. The reader contract: every line stands alone (`timestamp` RFC 3339
  of the turn's end with its offset and zone annotation, `session` — the
  session's uuid in the hyphenated form serde renders a `Uuid` by, the very
  form a root's dir is named by — and, for a subagent, `parent`); a line
  that does not parse
  or a `type` the reader does not know is skipped, so the format grows by
  gaining types, never by migrating; a turn's whole batch is one write under
  one process-wide lock; and the resume invariant — a session's history
  rebuilds from its last `compaction` line's `summary` plus its `message`
  lines after it. The whole file is written outside any sandbox, so no agent
  can rewrite its own history.
- `src/session/compaction.rs` — `Compactor` (a `Session` submodule): an agent hook that, once the last model call
  of a session reached `COMPACTION_THRESHOLD` of `CONTEXT_SIZE`, asks the same model
  to summarize what the model has already seen and sends it onwards as a
  `RequestPatch::history`. A patch reaches only the call it is made for (rig records a
  turn's messages apart from its request), so the hook re-applies the summary to every
  later call of the turn, and summarizes again once the compacted context passes the
  threshold. The summary request repeats the agent's preamble and tool definitions and
  continues the transcript the provider has just processed, so prompt caching prefills
  the ask alone (rig folds the ask into the trailing user message, so the transcript's
  own tokens stay a shared prefix); the cut never orphans a tool result from its call. A failed summary is
  logged and retried by the next call over the threshold. `Compaction` is the session's
  handle on the summary in force: a settled turn ends with the summary applied to its
  history (`Summary::persisted` keeps what the summary does not cover), a dead one
  resumes from the summary alone (`Summary::resumed`, and `Compaction::forget_tokens`
  drops the tokens tallied for the transcript that summary replaced so they cannot
  summarize the summary); `Compaction::take_notices` hands each finished summary to the
  session, which shows it on the channel as `Outgoing::Compacting`. `Session::builder` takes a `DynModel<Completion>` (a model
  erased from any concrete one, so the hook runs against rig's `MockCompletionModel`).
- `src/channels.rs` — `Channel` trait (`recv`/`send`/`end_turn`); a `recv` of `None`
  hangs the channel up — the session ends and hands the channel back to its `serve`;
  `send` is called for every streaming chunk; `end_turn` finalizes the turn.
- `src/channels/oneshot.rs` — `Oneshot`: a headless one-turn `Channel` (`recv`
  yields the task once, then `None`), which captures the trailing run of streamed
  `Text` in its `report` field — tool activity starts a new run, reasoning and
  compaction do not reset it (`Session::serve` returns the channel).
- `src/channels/socket.rs` — the socket machinery behind `serve`: a `bind`
  (binds `johnnie::socket_path()`, replaces any old socket, mode 0600, refuses
  a live listener) and an accept loop spawning
  one session task per connection (quiet on client hangup); the channel: input
  lines in, `Outgoing` JSON lines out, a `TURN_END` line at the end of each
  turn.
- `src/bin/johnnie-cli.rs` — the client: a dedicated task copies stdin lines to
  the socket while `main` reads and renders server events (ANSI colors,
  respects `NO_COLOR`); once connected it clears the screen (only on a
  terminal) before the first prompt; exits 0 on stdin EOF, 1 with "connection
  closed" when the daemon dies.
- `src/channels/telegram.rs` — Telegram channel (built from the config's token and
  user id): long-polls `getUpdates`, accepts
  private messages from that user only, and offers `/new` in the command menu
  (`setMyCommands`). `/new` — recognized by its `bot_command` entity, `@botname`
  suffix and arguments allowed — acks (behind anything a failed flush has
  deferred) and hangs the channel up (`recv` returns `None`). `serve` — the
  twin of `socket::serve` — runs a fresh
  session over the channel `Session::serve` handed back (keeping the update
  offset, on a fresh workspace); a failed session ends `serve` with `Err` (a supervisor restart
  rebuilds the channel); a `/new` sent mid-turn lands after the turn ends.
  Streams progress as
  `sendRichMessageDraft` (throttled to 1/s) and delivers each assembled message
  with `sendRichMessage` as soon as it is complete — mid-turn as well as, for the
  one still under assembly, at `end_turn`. Consecutive text/reasoning chunks are
  merged; tool calls and results render as `<details>` blocks (an in-flight tool
  call is a bare summary line; the server rejects an empty `<details>`); a
  compaction is a closed `<details>` titled `Compacting` with the summary as its
  body. A part opens a new message when it is a `Text` part (an answer must not
  be buried under the activity that led up to it) or when the message under
  assembly has grown past the 32768-char rich message limit; the cut waits while
  a tool call is still awaiting its result, and a part that renders to nothing
  opens nothing. The draft previews the message under assembly (a part overflowing
  the limit is truncated with an ellipsis); a flush that delivered clears the
  draft previewing its messages and rotates `draft_id`, so the next message
  animates under a fresh one. A turn's cut is lossless: its messages are its blocks in order (a block
  that alone exceeds the limit is also split at line breaks); a delivery that
  that fails partway stops there, and its undelivered messages go to `deferred` for
  the next flush to retry ahead of anything newer only when the failure is
  retryable
  (`is_retryable`: a transport failure, a 5xx or a 429/409 — every other 4xx
  and an `ok: false` on a 2xx repeat) — a transient API blip then defers a turn
  rather than silently losing part of it — while a failure the API will repeat
  drops that one message alone and still delivers the rest of the run, so one
  message the API will never take cannot jam the channel behind it forever.
  Note: `sendRichMessage*` are Rich Messages, standard since Bot API 10.1.
- `src/jobs.rs` — the scheduler for the config's `jobs`: one sequential loop (the
  `cron` and time-zone math is `croner`, local time) that always runs the job
  whose fire time comes first, replaying fire times that came due during earlier
  runs in order — nothing overlaps or is skipped. Each
  run is a fresh `Session` over `Oneshot`, `named` after itself (depth `0`,
  the config `preamble`, a workspace named after its slug); like any session
  it archives its transcript — the report is its last assistant message — to
  the session log itself, so a run saves no file of its own
  (all of a job's runs share its `sessions/<slug>` dir). An unparsable or never-firing cron
  expression stops the daemon at startup, a failing run just logs.
- `src/tools.rs` — shared `COMMON_USER_AGENT` and `WEB_CLIENT` (one `reqwest::Client`
  behind a `LazyLock`, built once with `WEB_TIMEOUT` (30s, body read included) and a
  5s connect timeout, so a hung request — a dead proxy, an unresponsive host — can
  never hold a session task, and so the sequential jobs scheduler, open forever; both
  web tools report a timeout as an `Ok` message from the one `web_timeout_message()`
  (a connect timeout is reqwest's only error that is a connect failure and a timeout
  at once — `is_connect() && is_timeout()` — which also keeps a refused connection or
  a DNS failure out of the timeout messages), like `run_bash` does with its own
  timeout; the Telegram client
  keeps its deliberate 30s `getUpdates` long-poll), and the tool registry:
  `ToolName` names every tool the runtime can build from data alone
  (`ToolName::register(server, facts)` adds the concrete tool to a `ToolServer`, baking
  in the session's `SessionFacts` (id, dir, model, context size, depth
  and whole toolset) wherever a tool needs it — rig implements `Tool` for every `PortableTool`,
  so no erasing wrapper is needed). A session's `ToolServer` is assembled
  dynamically from the names it was given.
- `src/tools/*.rs` — one file per tool. Each tool implements
  `rig::tool::PortableTool`: the web tools are unit structs, `run_bash` holds
  its session's workspace dir and `spawn_agent` its session's `SessionFacts`;
  the `Args` struct derives `Deserialize` +
  `schemars::JsonSchema`, and field doc comments become the schema descriptions.

### Tools

- `run_bash` — run a bash command via `bwrap` in a sandbox: whole filesystem
  read-only, the only writable place is the session's workspace
  (the `workspace/` subdir of its dir — `~/.local/state/johnnie/sessions/<id>/workspace`
  for a root — bind-mounted into the sandbox as
  `/tmp`, which is also the cwd; persists across the whole session and is
  shared with its subagents, see `src/session.rs`), no network,
  cleared env (only `PATH`, `TMPDIR=/tmp`, and the daemon's `HOME`); returns
  captured output plus the exit status or terminating signal on failure;
  a command is killed after `RUN_BASH_TIMEOUT` (10 min) and the result says so —
  a hung command must not stall the sequential jobs scheduler; the child is
  `kill_on_drop`, so a timeout (or a dropped tool call) SIGKILLs the sandbox
  now (bwrap is its pid namespace's init, so its whole process tree dies) and
  tokio reaps it in the background
- `spawn_agent` — delegates a task to a full subagent session (own agent, history
  and compaction, sharing the parent's dir — its workspace and the root's log)
  served over `Oneshot`, and returns its final
  report as the tool result; a child's `parent_id` is the spawning session's
  `id`, its own `id` a fresh uuid (uniqueness is the uuid's, so no per-parent
  counter is kept); the caller names the subagent's tools
  (`tools: [ToolName]` is required, `[]` for a tool-less agent) only from its own
  toolset — the tool's generated schema narrows the `tools` enum to the caller's
  tools, and a call naming any other tool is refused as a tool error without
  starting a subagent (so no session grows its toolset through delegation); an empty (or
  whitespace-only) prompt is refused as a tool error without starting a
  subagent, and so is any call from a session already `MAX_SUBAGENT_DEPTH` (3)
  generations deep; the subagent's own events reach the parent
  channel only as the usual `ToolCall`/`ToolResult` envelope, its session runs in a
  separate task (aborted if the tool call is dropped mid-turn) so neither a panic
  nor a vanished caller can harm the daemon
- `web_fetch` — fetch a URL over the shared `WEB_CLIENT`; HTML is converted to markdown
  with `dom_query`; a non-2xx response returns the status instead of the page, a
  `WEB_TIMEOUT` expiry the timeout message; a successfully fetched page is converted
  once and its content sits in the process-wide `WEB_FETCH_CACHE` shared by every
  session and subagent — so a URL is downloaded and converted once and its later
  `start_index` pages are served from the cache; every fetch or read of a page
  re-arms its `WEB_FETCH_TTL` (10 min), so a page read page by page is never
  re-fetched — an expired page is not dropped on expiry but by the next insert,
  whose sweep leaves the map no larger than one TTL window of distinct URLs
  (only concurrent first fetches of a URL convert it twice); a failure is never
  cached
- `web_search` — DuckDuckGo HTML endpoint over the shared `WEB_CLIENT`, returns numbered
  results; a non-2xx response returns the status, a `WEB_TIMEOUT` expiry the timeout
  message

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

- `deploy.sh` — builds in release mode, (re)points `~/.service/johnnie` at
  the repo root (it is itself the service directory now), links `johnnie-cli`
  from `target/release` into `~/.local/bin`, and restarts the service via `sv`.
- `run` — the daemon's runit run script, in the repo root (one service, so no
  `services/` tree); appends the daemon's output to `johnnie.log` beside it
  (gitignored, like the `supervise/` dir runit creates).
- The daemon's `provider.base_url` is the completion endpoint it talks to
  directly (a local `llama.cpp`): the old `johnnie-mitmdump` flow-logging
  proxy is gone, its dumps superseded by the session log (see
  `src/session/recorder.rs`).
