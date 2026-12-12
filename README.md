<p align="center">
  <img src="site/public/favicon.svg" width="44" alt="Mizar" />
</p>

<h1 align="center">Mizar</h1>

<p align="center">
  Terminal-native AI coding agent &amp; embeddable runtime built on the Cordis microkernel in Rust.
</p>

<p align="center">
  <a href="https://github.com/Mieluoxxx/Mizar/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/Mieluoxxx/Mizar/ci.yml?branch=main&label=CI" alt="CI" /></a>
  <a href="https://github.com/Mieluoxxx/Mizar/releases/latest"><img src="https://img.shields.io/github/v/release/Mieluoxxx/Mizar" alt="Latest Release" /></a>
  <a href="https://mieluoxxx.github.io/Mizar/en/"><img src="https://img.shields.io/badge/docs-GitHub%20Pages-0969da" alt="Docs" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/Mieluoxxx/Mizar" alt="MIT License" /></a>
</p>

<p align="center">
  <a href="https://mieluoxxx.github.io/Mizar/en/">Docs</a> · <a href="https://mieluoxxx.github.io/Mizar/">中文文档</a> · <a href="https://github.com/Mieluoxxx/Mizar/releases">Releases</a> · <a href="docs/plugins.md">Architecture</a> · <a href="docs/cordis-paradigm.md">Cordis Paradigm</a> · <a href="docs/plugin-development.md">Plugin Guide</a> · <a href="CONTRIBUTING.md">Contributing</a>
</p>

---

**Mizar** is a 32-crate Rust workspace built on the [`cordis`](docs/cordis-paradigm.md) plugin microkernel (`arXiv:2608.25512`), delivering a single `mizar` binary that serves three first-class modes: an interactive fullscreen TUI workbench, a deterministic headless `exec` runner for CI/evals, and a multi-session stdio JSON-RPC 2.0 `bridge` host for external applications.

### Quick Start

Install the prebuilt binary on macOS (Apple Silicon / Intel) or Linux (`x86_64` / `arm64`) from [GitHub Releases](https://github.com/Mieluoxxx/Mizar/releases):

```sh
curl -fsSL https://raw.githubusercontent.com/Mieluoxxx/Mizar/main/scripts/install.sh | sh
```

Upgrade anytime with `mizar update` (set `MIZAR_SKIP_VERSION_CHECK=1` or `MIZAR_OFFLINE=1` to disable startup update checks). The built-in `grep` tool uses `ripgrep` (`rg`) and `bash` can use `fd`—interactive TUI installs both on demand into `~/.mizar/bin` (with automatic mirror fallback), or run `mizar install-tools`.

Or build from source (requires **Rust 1.98.0+**, edition 2024, pinned in [`rust-toolchain.toml`](rust-toolchain.toml)):

```sh
# Offline TUI demo (no model credentials required)
# Linux virtual consoles default to English. Override with MIZAR_TUI_LANG=en or zh.
cargo run -p mizar-tui --bin mizar -- --mock --read-only

# Connect directly with an API key
export DEEPSEEK_API_KEY="sk-..."   # also supports OPENAI_API_KEY / ANTHROPIC_API_KEY
cargo run -p mizar-tui --bin mizar -- -C /path/to/repo

# Headless single-turn execution with live NDJSON & structured trace export
mizar exec --json --trace-out trace.json -C /path/to/repo "Summarize workspace layout"

# Or install locally from the workspace
cargo install --locked --path crates/mizar-tui
```

### Highlights

- **Cordis Plugin Microkernel ([`arXiv:2608.25512`](docs/cordis-paradigm.md))**: 32 composable Rust crates with revertible effects, reactive dependency injection, and two-phase unload barriers so plugins, MCP servers, and model routes hot-reload cleanly without restarting the process. Pure core crates stay async-free, while `mizar-client` and `mizar-bridge` stay zero-terminal for direct desktop embedding.
- **One Runtime, Three Modes (`mizar` / `exec` / `bridge`)**: Switch effortlessly between the interactive TUI workbench (`mizar`), deterministic headless automation (`mizar exec` with live NDJSON, `--trace-out`, and explicit exit codes), and a long-lived JSON-RPC 2.0 v1.0 host (`mizar bridge` + zero-dependency [`@mizar/sdk`](sdk/ts/)).
- **KV-Cache-First Context Engineering**: Built around strict prompt-prefix stability—a minimal 4-tool default (`read`/`bash`/`edit`/`write`), startup-static `AGENTS.md` / `CLAUDE.md` budgeting (`64 KiB`), on-demand `tool_search` and `<available_skills>` (`SKILL.md`) pointers, hot-cache-aware tail pruning, and `Compaction B-5` with post-compaction stale-write guards.
- **Isolated QuickJS `codemode` & MCP**: Connect Stdio and Streamable HTTP/SSE MCP servers (including resources) via `mcp.json`, and batch or chain tools in a single turn inside an isolated `rquickjs` sandbox with transactional `store()`/`load()` state and structured failure-recovery receipts.
- **Multi-Session Isolation & Traceable Reliability**: Tolerant append-only JSONL sessions with SHA-256 image blobs, OS `flock` single-writer leases, `/tree` branching, and end-to-end `traceId` diagnostics with automatic secret scrubbing. In `mizar bridge` v1.0, each session supports isolated `cwd`/`env`, kernel-level `secretEnv` redaction (`[secret:<KEY>]`), delta tool policies, mid-turn `turn.steer`, reverse `tool.invoke` / `yieldTurn`, and idle `session.unload`.
- **Terminal-Native Workbench & Built-In Profiler**: A fullscreen TUI with paired OSC 8 clickable hyperlinks, `!` / `!!` local Bash (context-injected or zero-token), `@file#L1-40` mentions, OpenAI Completions / Responses / Anthropic Messages adapters, and an interactive `/trace` 3-lane profiler (`Ctrl+T`).

### Upgrading to 0.3.0

Missing model configuration now stops startup. For demos, use `mizar --mock` or `mizar bridge --mock`. Build without the demo adapter with `cargo build -p mizar-tui --no-default-features`. Provider configuration uses `api`, `name` and `authHeader`. The edit tool requires a nonempty `edits` array.

The Bridge and SDK now accept only `none` (default) and `coding`. The former `legacy` mode is rejected, not upgraded to a toolset with write access. For read-only hosts, keep `none` and register only the tools you need. TUI and `exec` still support `--read-only`. See [Rust and configuration migration](docs/plugins.md#tool-migration).

### Documentation & Development

- **Online Docs**: [English](https://mieluoxxx.github.io/Mizar/en/) · [中文文档](https://mieluoxxx.github.io/Mizar/) (deployed to GitHub Pages via [`.github/workflows/pages.yml`](.github/workflows/pages.yml))
- **Docs Site Source**: [`site/`](site/) (Chinese & English Astro + Pagefind site)
  ```sh
  pnpm --dir site install --frozen-lockfile
  pnpm --dir site dev
  ```
- **Architecture & Theory**: [`docs/plugins.md`](docs/plugins.md) (32 workspace crates) · [`docs/cordis-paradigm.md`](docs/cordis-paradigm.md) (Cordis formal invariants) · [`docs/plugin-development.md`](docs/plugin-development.md) (Cordis native plugin development & replacement guide)
- **TypeScript SDK**: [`sdk/ts/`](sdk/ts/) (`@mizar/sdk`, zero runtime dependencies, bundled as `mizar-sdk-<tag>.tgz` on GitHub Releases)
- **Contributing**: [`CONTRIBUTING.md`](CONTRIBUTING.md) · **Repository Rules**: [`AGENTS.md`](AGENTS.md)

### License

[MIT](LICENSE)
