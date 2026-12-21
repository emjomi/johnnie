# Johnnie

Johnnie is a Linux-only personal AI agent written in Rust, built primarily for local models served over an OpenAI-compatible API (such as `llama.cpp`).

Why Johnnie over heavier agent harnesses:

- Built for local models: minimal 5-tool schema, strict pagination/byte caps for text, PDFs, and images
- KV-cache-friendly compaction: summarizes at `0.9 * context_size` by continuing the exact `preamble`, `tools` order, and transcript so local prefill stays cheap, without orphaning tool results
- Single Rust daemon: Telegram, Unix socket CLI, and a sequential cron scheduler (replays missed runs without overlap) — no Python/Node runtime, Docker, or external database
- Read-only host sandboxing via `bwrap`: `run_bash` sees the host read-only (hiding `/run` and any runtime dir outside it; `/tmp` is bound to writable `workspace/`), with cleared env and a per-run `allowed_hosts` egress proxy (offline when `[]`)
- Least-privilege delegation and strict config: `spawn_agent` caps depth, narrows tools to the caller's subset, and inherits `allowed_hosts`; `config.toml` rejects unknown fields
- Append-only `transcript.jsonl` stored outside `workspace/` (unmodifiable from `run_bash`), with per-call token usage and compaction cost

## Installation

Make sure you have the following dependencies installed on your system:

- [Rust](https://www.rust-lang.org/tools/install)
- `bwrap` (bubblewrap) and `bash` (for `run_bash`)
- `socat` (only when `allowed_hosts` is non-empty)

Install Johnnie using Cargo:

```sh
cargo install --git https://github.com/emjomi/johnnie
```

Download the example configuration and edit it (at minimum, set `[provider]` to match your endpoint and model's `context_size`):

```sh
mkdir -p ~/.config/johnnie
curl -fsSL https://raw.githubusercontent.com/emjomi/johnnie/master/config.example.toml \
  -o ~/.config/johnnie/config.toml
```

See [`config.example.toml`](config.example.toml) for all options.

## Usage

Start the daemon (or set it up as a user service with `systemd`, `runit`, `OpenRC`, etc.):

```sh
johnnie
```

Chat with the agent via your Telegram bot (if `channels.telegram` is enabled; send `/new` to start a fresh session) or using the CLI client:

```sh
johnnie-cli
```

Or send an initial prompt right away:

```sh
johnnie-cli -p "Hi!"
```

### Tools

Available tools:

- `read_file` — reads and paginates text, renders PDFs to PNG, and returns JPEG/PNG/GIF/WebP images
- `web_fetch` — fetches, caches, and paginates URLs (plain text, JSON, HTML -> Markdown, PDF, and JPEG/PNG/GIF/WebP images)
- `web_search` — searches the web via DuckDuckGo
- `run_bash` — runs bash commands in a read-only `bwrap` sandbox with writable `workspace/` at `/tmp` and a per-run `allowed_hosts` egress proxy
- `spawn_agent` — delegates tasks to subagents with bounded depth and a subset of caller tools

> Note: `allowed_hosts` applies only to `run_bash`, not `web_fetch` or `web_search`. Combined with `read_file` or `run_bash`, a prompt injection can exfiltrate user-readable host data via `web_fetch` URLs or `web_search` queries.

### Paths

| | Path | Fallback |
|---|---|---|
| Config | `$XDG_CONFIG_HOME/johnnie/config.toml` | `~/.config/johnnie/config.toml` |
| Sessions | `$XDG_STATE_HOME/johnnie/sessions/<uuid\|job>/` | `~/.local/state/johnnie/sessions/<uuid\|job>/` |
| Socket | `$XDG_RUNTIME_DIR/johnnie.sock` | `/run/user/<uid>/johnnie.sock` |

Each session directory holds `transcript.jsonl` and `workspace/`.
