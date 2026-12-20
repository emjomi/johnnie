# AGENTS.md

## Project

Johnnie is a Linux-only personal AI agent in Rust (edition 2024) on `rig`.
A single daemon serves the agent over Telegram and a Unix socket (`johnnie-cli`
is its client) and runs cron-scheduled jobs. Every session — root, job, or
subagent — logs committed messages as JSON lines to its session `transcript.jsonl`.

## Commands

- `cargo run` — run the daemon (requires `config.toml`; `run_bash` needs `bwrap` and `bash`,
  plus `socat` when `allowed_hosts` is non-empty)
- `cargo run --bin johnnie-cli` — interactive client (`-p/--prompt <text>` sends
  the initial message)
- `cargo fmt --check` — formatting check
- `cargo clippy --all-targets` — must pass with zero warnings
- `cargo test` — in-module unit/integration tests using `TestAgent` and rig's
  `MockCompletionModel` (`test-utils` feature); no CI. Full suite requires Linux
  namespaces for `bwrap`, plus Bash, `socat`, and `curl` for `run_bash` tests.
  Keep tests offline (no real LLM endpoints or external network calls).

## Configuration & Paths

Config lives at `$XDG_CONFIG_HOME/johnnie/config.toml` (fallback
`~/.config/johnnie`), read once at startup with `deny_unknown_fields`. Missing
or invalid config aborts startup. XDG env vars count as set only when absolute.

| Section | Fields | Purpose |
|---|---|---|
| `preamble` | | System prompt |
| `tools` | | Root session toolset (Telegram and socket) |
| `allowed_hosts` | | `run_bash` egress proxy rules for root sessions |
| `provider` | `base_url`, `api_key`, `model.name`, `model.context_size` | OpenAI-compatible endpoint (compaction triggers at `0.9 * context_size`) |
| `channels.telegram` | `enabled`, `token`, `user_id` | Bot token and sole authorized user |
| `channels.socket` | `enabled` | Unix socket for `johnnie-cli` |
| `[[jobs]]` | `name`, `cron`, `tools`, `prompt`, `allowed_hosts` | Scheduled task (unique slug `[a-z0-9_-]+`, croner 5/6-field local time, independent `tools`/`allowed_hosts`, non-empty prompt) |

- `tools` and `allowed_hosts` are required at top level and in every `[[jobs]]`;
  `jobs` may be omitted. `enabled` is required on each channel; with both off,
  the daemon runs jobs only.
- `RUST_LOG` defaults to `warn,johnnie=info`; when `HTTP(S)_PROXY` is set,
  `NO_PROXY` must include `127.0.0.1,localhost` for local completion endpoints.
- Socket path: `$XDG_RUNTIME_DIR/johnnie.sock` (fallback `/run/user/<uid>` from
  `$HOME`'s owner).
- Session dirs: `$XDG_STATE_HOME/johnnie/sessions/<uuid|job-slug>/` (fallback
  `~/.local/state`), holding `transcript.jsonl` (shared by the delegation tree)
  and `workspace/` (shared writable sandbox dir). Sessions are never deleted.

## Architecture

- `src/lib.rs` — shared wire protocol (`Outgoing`, `TURN_END`) and XDG helpers
- `src/main.rs` — daemon `JoinSet` (first task exit stops all) and
  `reqwest-retry` completion client
- `src/bin/johnnie-cli.rs` — Unix socket CLI client (ANSI, respects `NO_COLOR`)
- `src/config.rs` — `config.toml` parsing and validation (including
  never-firing cron checks)
- `src/jobs.rs` — sequential `croner` scheduler (replays missed due runs in
  order)
- `src/session.rs` — `Session<C: Channel>` built via `Session::builder(..)`
  and one origin: `root()`, `named(slug)`, or `spawned_by(..)`
- `src/session/compactor.rs` — `Compactor` hook; summarizes when last call hits
  `0.9 * context_size` without orphaning tool results from their calls; summary
  request repeats agent `preamble` and `tools` in exact order for prompt caching;
  forgets tallies from failed runs
- `src/session/recorder.rs` — `Recorder` hook; owns live history and writes
  `transcript.jsonl` incrementally (`on_completion_call` / `on_run_settled`).
  Failed turns leave committed messages plus `turn_failed`; killed daemons leave
  no marker. Dangling tool calls stay display-only in the log, never in live history
- `src/channels.rs` — `Channel` trait (`recv`, `send`, `end_turn`)
- `src/channels/oneshot.rs` — headless one-turn channel returning trailing text
  for jobs and `spawn_agent`
- `src/channels/socket.rs` — `0600` Unix socket listener, one session task per
  client
- `src/channels/telegram.rs` — `getUpdates` long-poll (private messages from
  single `user_id`, `/new`
  starts fresh root session, throttled draft streaming). Cuts messages where a
  `Text` part begins and never splits an unanswered tool call; retryable send
  failures defer the queue while permanent refusals drop one message. `getUpdates`
  backs off `RETRY_DELAY`..`RETRY_CAP`, logging once per stall
- `src/tools.rs` — `ToolName` registry, `SessionFacts`, and shared `WEB_CLIENT`
- `src/tools/content.rs` — shared `Content::parse` (`infer` sniffing, UTF-16 BOM
  and legacy text decoding via `encoding_rs`/`chardetng`), `Pagination::paginate`,
  and size/image limits for `read_file` and `web_fetch`
- `src/tools/read_file.rs` — reads text, PDFs (`hayro`), and supported images
  within `MAX_CONTENT_BYTES`. Resolves `~` to home and `/tmp` or relative paths
  to `workspace/`; checks `metadata` before reading to refuse non-regular files
  (FIFO, `/dev/zero`)
- `src/tools/run_bash.rs` & `src/tools/run_bash/` — `bwrap` sandbox (`sandbox.rs`),
  egress policy (`policy.rs`), Hyper HTTP/1.1 & `CONNECT` proxy (`proxy.rs`),
  and `socat` relay (`relay.sh`):
  - `/run` is a read-only tmpfs (external runtime dir masked read-only;
    `/run/media` rebound read-only when unoverlapped; missing runtime dir
    allows only offline runs).
  - Pre-DNS checks: portless rules allow 80/443; direct IPs need an IP rule.
    Allowed names accept only globally routable DNS answers (IPv4-mapped IPv6
    uses the IPv4 filter; native IPv6 requires `2000::/3`) or explicit IP rules;
    trailing dots are ignored for matching and kept for DNS.
  - Egress socket lives under the runtime dir (runtime path `<= 57` bytes on
    Linux; `relay.sh` readiness pipe). Invalid `Connection` returns 400/502.
  - Timeout kills the tree and fails as `timeout`; non-zero exit stays `Ok`.
- `src/tools/spawn_agent.rs` — runs a subagent over `Oneshot` in an aborted-on-drop
  task (depth < `MAX_SUBAGENT_DEPTH`, `tools` capped to caller's)
- `src/tools/web_fetch.rs` — fetches & caches `Arc<Content>` (HTML via `dom_query`).
  Refuses bodies over `MAX_CONTENT_BYTES` before full buffering (declared length
  and streaming chunked); maps non-2xx statuses to `ToolErrorKind` and never
  caches failures or over-cap bodies (`401/403` → `permission_denied`, `404/410`
  → `not_found`, `429` → `rate_limited`, `5xx` → `provider`, else `other`)
- `src/tools/web_search.rs` — DuckDuckGo HTML search returning numbered results
  (filters `.links_main` to non-empty title + `http(s)` link; HTTP 202 →
  `rate_limited`)
- `src/test_utils.rs` — shared `#[cfg(test)]` fixtures (`TestDir`, `all_tools()`,
  `TestAgent`)

## Invariants & Conventions

- **Session resume & history**: live history rebuilds from the last `compaction`
  line's summary plus subsequent `message` lines, never ending on an unanswered
  tool call. `transcript.jsonl` stays outside `workspace/` so no sandboxed
  command can tamper with it.
- **Sandbox & egress**: `run_bash` mounts the host read-only with only
  `workspace/` (bound at `/tmp`) writable; `allowed_hosts = []` keeps it offline.
  Subagents inherit parent `allowed_hosts` and a subset of parent `tools`.
- **Media handling**: only JPEG, PNG, GIF, and WebP are sent as model-visible
  image parts (SVG/HEIC/HEIF fail completion as data URLs and stay text notes).
  Tool descriptions pull this list from `CARRIED_IMAGE_TYPES` so they cannot drift.
- **Errors & logging**: non-fatal channel errors log with `tracing::warn!` and
  continue; fatal errors propagate with `?`. Daemon logs to stdout without ANSI;
  `johnnie-cli` uses `eprintln!`. Always pass Telegram `reqwest::Error` through
  `.without_url()` before logging so the bot token is never exposed.
- **Commits**: imperative and concise (e.g. `"Add run_bash tool"`).
