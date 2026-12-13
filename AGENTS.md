# AGENTS.md

## Project

Johnnie — a personal AI agent in Rust on the `rig` framework. One daemon
serves the agent over two channels, Telegram and a Unix socket (`johnnie-cli`
is its client), and runs cron-scheduled jobs. Every session — root, job or
subagent — appends every message it commits as a JSON line to its session log.

## Commands

- `cargo run` — the daemon (needs `config.toml`; `run_bash` needs `bwrap`, plus
  `socat` only when `allowed_hosts` is non-empty)
- `cargo run --bin johnnie-cli` — interactive client for a running daemon (`-p/--prompt <text>` pre-sends the first message)
- `cargo clippy` — must pass with no warnings
- `cargo test` — in-module tests (rig's `MockCompletionModel`, behind its
  `test-utils` feature); no CI. The full suite needs Linux with namespaces
  available to `bwrap`, plus Bash, `socat`, and `curl` for the `run_bash` tests.

## Configuration

`$XDG_CONFIG_HOME/johnnie/config.toml` (fallback `~/.config/johnnie`), read
once at startup; missing, unparsable or `context_size = 0` stops the daemon.
An XDG basedir env var counts as set only when absolute.

| Section | Fields | Purpose |
|---|---|---|
| `preamble` | | the agent's system prompt |
| `tools` | | the toolset of the root (Telegram and socket) sessions |
| `allowed_hosts` | | `run_bash` proxy rules for Telegram and socket sessions |
| `provider` | `base_url`, `api_key`, `model.name`, `model.context_size` | OpenAI-compatible endpoint (normally a local `llama.cpp`); its context size times 0.9 is where compaction kicks in |
| `channels.telegram` | `enabled`, `token`, `user_id` | bot token; the only user allowed to talk to the bot |
| `channels.socket` | `enabled` | the socket `johnnie-cli` talks to |
| `[[jobs]]` | `name`, `cron`, `tools`, `prompt`, `allowed_hosts` | scheduled task — slug name (also its session dir name), croner expression (5 Unix fields, or 6 with seconds first, local time), toolset, non-empty prompt of each run |

`tools` and `allowed_hosts` are required at the top level and in every
`[[jobs]]` entry; `jobs` may be omitted entirely, leaving the daemon with only
its channels.
Each job's lists are independent of the top-level ones; subagents inherit their
parent's `allowed_hosts` and are capped to a subset of its `tools`. Use `allowed_hosts = []` to keep `run_bash` offline. For example,
`["pypi.org", "*.pythonhosted.org"]` permits those hosts on ports 80 and 443;
an explicit port such as `"example.org:8443"` permits only that port.
The proxy checks the requested host and port before DNS. A direct IP requires
an explicit IP rule covering the requested port. For an allowed name,
it connects only to a public DNS answer or an IP explicitly allowed on that port.
A trailing dot is ignored when matching host rules but kept for DNS resolution.
The DNS filter excludes special-purpose ranges without global reachability and
requires native IPv6 answers to be in `2000::/3`. IPv4-mapped answers use the
IPv4 filter.

`enabled` is required of every channel; a disabled one is never started, and
with both off the daemon just runs its jobs. `.env` (gitignored, loaded via
`dotenv`) keeps only `RUST_LOG`, `HTTP(S)_PROXY` and `NO_PROXY`, whose value
must contain `127.0.0.1,localhost` so a completion to the local endpoint does
not leave through the external proxy.

Paths — the socket at `$XDG_RUNTIME_DIR/johnnie.sock` (`/run/user/<uid>`, the
uid taken from `$HOME`'s owner) and sessions under
`$XDG_STATE_HOME/johnnie/sessions` (`~/.local/state`) — one dir per root
session (by uuid) or per job (by slug), each holding the `transcript.jsonl`
the whole delegation tree logs to and the `workspace/` its `run_bash` writes;
sessions are never deleted.

## Architecture

`Session<C: Channel>` (`src/session.rs`) is one conversation — a rig agent
(capped at `MAX_TURNS` turns), its history, its dir — driven by `serve`,
which alternates `recv`ing a line with running a turn. Build one with
`Session::builder(..)` plus exactly one origin, since an origin consumes the
builder and can neither be combined nor skipped — `root()` for socket and
Telegram sessions (`/new` starts a fresh root), `named(slug)` for a job (every
run shares the slug's dir and log), `spawned_by(..)` for a subagent (fresh id,
the parent's dir, one level deeper).

- `src/lib.rs` — the wire protocol both binaries share — `Outgoing` events as
  newline-delimited JSON, the `TURN_END` sentinel line (`null`, never a valid
  event) closing a turn, and the XDG path helpers.
- `src/config.rs` — `config.toml` deserialized with `deny_unknown_fields` and
  validated (positive `context_size`, unique slug job names, non-empty prompts).
- `src/main.rs` — the daemon — a `JoinSet` holds the job scheduler and the
  enabled channels, and the first task to end ends the daemon (dropping the
  set aborts the rest). Completions ride a `reqwest-retry` middleware client,
  because rig never retries a completion itself.
- `src/channels.rs` — the `Channel` trait — `recv` (`Ok(None)` hangs the
  channel up), `send` (every streaming chunk), `end_turn` (finalize the turn).
- `src/channels/socket.rs` — binds the socket (0600, replaces a stale one,
  refuses to displace a live listener), one session task per connection; a
  client hanging up ends its session quietly.
- `src/channels/oneshot.rs` — `Oneshot`, a headless one-turn channel, captures
  the turn's trailing text segment as its `report`, the result of every
  `spawn_agent` and job run.
- `src/channels/telegram.rs` — long-polls `getUpdates`, accepting private
  messages from the configured user only; `/new` starts a fresh session over
  the same channel. Chunks stream as throttled drafts and assemble into rich
  messages, cut wherever a `Text` part begins (an answer is never buried
  under the activity that led to it) and never while one of the message's
  tool calls awaits its result. A retryable send failure defers that message
  and everything behind it; a failure the API will repeat drops only its own
  message. A retryable `getUpdates` failure is retried after a wait that
  doubles from `RETRY_DELAY` to `RETRY_CAP` and is said once per stall: the
  first failure warns, the attempts behind it speak only at `debug`, and one
  recovery line closes the stall.
- `src/session/compactor.rs` — the `Compactor` agent hook, the compaction
  policy alone: once the last model call reaches 0.9 of the context, the same
  model summarizes what it has already seen, and that summary is patched into
  every later request of the turn (a `RequestPatch` reaches only the call it is
  made for); the tokens a dead run tallied are forgotten, so they never make
  the next turn summarize their own summary. The summary request repeats the
  agent's own preamble and tool definitions and continues the just-processed
  transcript, so prompt caching prefills the ask alone; the cut never orphans a
  tool result from its call. Every summary is reported to the session's
  `Recorder`, which logs it on the very cut the live request replaces — with the
  context size that triggered it and the counters the summary request itself
  cost, so what a compaction cost is read from the archive too.
- `src/session/recorder.rs` — the session log and the live history in one
  agent hook: the run's one writer and the history's one owner. Each
  `on_completion_call` archives the messages the call newly sees and mirrors
  them into the live history; `on_run_settled` (which rig fires before the
  stream's terminal item) logs the run's committed remainder and cuts the live
  history on the run's last summary — so a crash never loses an archived
  message, a line's timestamp is its write time, and the live history always
  equals what the model last saw. A dead turn leaves its committed messages,
  then the session's `turn_failed` line; a killed daemon leaves a partial turn
  with no marker at all. Those committed messages also go on living in the
  history — minus a last tool call left unanswered, which stays a display-only
  line in the log, as a live history may never end on an unanswered call. Every
  `message` line identifies the model call that made it, and assistant lines
  carry their call's endpoint counters so costs sum directly from the archive.
  A run dropped before settling leaves its last call's counters unclaimed. The resume
  invariant — a session's history rebuilds from its last `compaction` line's
  summary plus the `message` lines after it, which is the live request's own
  history. The file lives outside every sandbox, so no agent can rewrite its
  own history.
- `src/test_utils.rs` — the crate's shared `#[cfg(test)]` fixtures — a self-cleaning `TestDir` (a session dir in session tests, any fixture dir in tool tests), an `all_tools()` full toolset, and a `TestAgent` mock-model agent wired with the production hook pair (`Probe` and other local fixtures stay in their owner's `mod tests`).
- `src/jobs.rs` — one sequential croner loop — the earliest fire time goes
  first, fire times due during a run are replayed in order, so nothing
  overlaps or is skipped. A never-firing expression is fatal at startup; a
  failing run is only logged.
- `src/tools.rs` — the `ToolName` registry — `register(server, facts)` bakes a
  session's `SessionFacts` (id, dir, model, context size, depth, toolset,
  allowed_hosts) into the tools that need one, and the shared `WEB_CLIENT`'s
  timeouts keep a hung
  web request from ever holding a session task or the jobs scheduler.
- `src/tools/content.rs` — the content parsing and pagination `read_file` and
  `web_fetch` share — `Content::parse` on `infer`'s magic-byte matchers (what it
  types as text stays text, an image only becomes a model-visible image when it
  is one of the four types the endpoint renders — the image types rig knows
  beyond them, SVG and HEIC/HEIF, would fail the completion as data URLs, so
  they are named in their note like any other media), `Pagination::paginate`,
  and `MAX_CONTENT_BYTES` — the size both readers refuse whole, by size alone,
  before reading or downloading it; both tools' descriptions spell their image
  list from `CARRIED_IMAGE_TYPES`, so what the model reads can never drift from
  what the sniffer carries.
- `src/tools/*.rs` — one `rig::tool::PortableTool` unit struct (or a struct
  holding its session facts) per file; `Args` field doc comments are the JSON
  schema descriptions the model sees. `src/tools/run_bash/` holds the egress
  policy, Hyper proxy, and `sandbox.rs`, which owns the `bwrap` process,
  relay readiness, and output capture.
- `src/bin/johnnie-cli.rs` — the client — a task copies stdin lines to the
  socket while `main` renders server events (ANSI, respects `NO_COLOR`). Exits
  0 on stdin EOF, 1 with "connection closed" when the daemon dies.

## Tools

- `read_file` — reads a regular file at any path the daemon can (`~` is the
  user's home, `/tmp` and relative paths the session's `workspace/` — the
  `SANDBOX_WORKSPACE` view `run_bash`'s sandbox binds); a directory, device
  or pipe is refused as `invalid_args`, a missing path as `not_found`. Content
  is parsed from the file's bytes, never its name, by the `Content::parse`
  `web_fetch` shares: a sniffed image the endpoint renders (JPEG, PNG, GIF,
  WebP) comes back as an image part the model sees (whole, never resized or
  cut, unless its base64 size exceeds `TOOL_IMAGE_LIMIT`), a PDF is parsed
  with `hayro` and paged by pages (as many PNG pages as fit in `TOOL_IMAGE_LIMIT`,
  warning when even the first page exceeds it), any other sniffed media and
  undecodable binary as an `Ok` note naming its type, text as `TOOL_TEXT_LIMIT`
  character pages (capped by an optional `limit`) through the shared
  `Pagination::paginate`, and a file over `MAX_CONTENT_BYTES` refused by its
  metadata alone — never read — as an `Ok` note naming its byte size.
- `run_bash` — bash via `bwrap` — whole filesystem read-only, the session's
  `workspace/` (the sandbox's `/tmp` and cwd, shared with its subagents) the
  only writable place, env cleared, no direct network access. `/run` is a
  read-only tmpfs (an existing host runtime dir outside `/run` is masked
  read-only too), with `/run/media` rebound read-only when present and not
  overlapped by the runtime dir; a missing runtime dir allows only offline
  runs, and a non-directory or workspace-overlapping runtime dir stops the
  run before it starts. With non-empty `allowed_hosts`, each run binds
  `johnnie/<run-uuid>.sock` under the canonical runtime dir (at most 57 bytes
  for the runtime path on Linux, unlinked on drop); `relay.sh` starts `socat`,
  confirms receipt of the full readiness response from `socat`, signals
  readiness on a separate pipe, and execs the command with proxy env vars and
  stdin closed.
  The Hyper HTTP/1.1 proxy checks each request's target (including on reused
  connections), races allowed DNS answers under a shared connect timeout,
  opens a fresh upstream connection per plain HTTP request, and pumps HTTPS
  over opaque `CONNECT` tunnels. An invalid `Connection` header yields 400
  for a client request or 502 for an upstream response. After a client closes
  its write side, the relay can still deliver the reply until the command timeout. Proxy setup
  failures error without running the command; streaming stdout and stderr keep
  the exact trailing characters (including trailing whitespace) within
  `TOOL_TEXT_LIMIT` characters, a timeout kills the
  whole process tree and fails as `timeout` with any captured tail; a command's
  own failed exit stays an `Ok` result — the tool ran, the command did not.
- `spawn_agent` — a full subagent session one generation down, over `Oneshot`,
  sharing the parent's dir; its final report is the tool result. Refused for
  an empty prompt, at depth ≥ `MAX_SUBAGENT_DEPTH`, or for a tool outside the
  caller's toolset (the generated schema already narrows the `tools` enum to
  the caller's own tools). The subagent runs in a separate task, aborted if
  the call is dropped, so neither a panic nor a vanished caller can harm the
  daemon.
- `web_fetch` — HTML becomes markdown via `dom_query`; a sniffed image — the
  bytes outrank the `Content-Type` the server claimed — comes back whole as an
  image part the model sees, and sniffed non-image media and an undecodable
  binary as an `Ok` note naming the type. A timeout answers as
  `timeout`, a connect failure as `network`, and a non-2xx as the kind its
  status names (`not_found` 404/410, `rate_limited` 429, `permission_denied`
  401/403, `provider` 5xx, else `other`).
  A body over `MAX_CONTENT_BYTES` never fills RAM either: a declared length is
  refused before downloading, a chunked one is dropped as it streams past the
  cap, both as an `Ok` note. A fetched body is parsed via `Content::parse` (text
  is converted once by `convert_page`, its claimed content type naming the
  reading: plain as is, json pretty-printed, html to markdown), and the
  `Arc<Content>` is cached process-wide; a read re-arms the TTL, so paging with
  `start`/`limit` never re-fetches; over-cap bodies and failures are never
  cached.
- `web_search` — the DuckDuckGo HTML endpoint; a numbered list of the real
  findings only: a `.links_main` is a result only with a non-empty title and
  an openable `http(s)` link, so ad slots and related-search blocks sharing
  the container never become a line and a page with nothing left answers
  `No results were found.`; a bot block (202) answers as `rate_limited`, a
  timeout as `timeout`, a connect failure as `network`.

## Conventions

- Rust 2024, `tokio` async, `anyhow::Result` for errors.
- Non-fatal channel errors are logged with `tracing::warn!` and the loop
  continues; fatal ones propagate with `?`. The daemon logs plain (no ANSI)
  stderr via `tracing` for `svlogd`; `johnnie-cli` prints its errors with
  `eprintln!`.
- Telegram request URLs carry the bot token, so their reqwest errors go
  through `without_url()` before they can reach the log.
- Commit messages are imperative and concise ("Add run_bash tool").

## Deployment

- `deploy.sh` — release build, (re)points `~/.service/johnnie` at the repo
  root (it is itself the service dir), links `johnnie-cli` into
  `~/.local/bin`, and restarts the service via `sv`.
- `run` — the daemon's runit run script, in the repo root; appends its output
  to `johnnie.log` beside it (gitignored, like the `supervise/` dir runit
  creates).
