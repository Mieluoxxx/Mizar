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
  <a href="https://mieluoxxx.github.io/Mizar/en/">Docs</a> ·
  <a href="https://mieluoxxx.github.io/Mizar/">中文文档</a> ·
  <a href="https://github.com/Mieluoxxx/Mizar/releases">Releases</a> ·
  <a href="docs/plugins.md">Architecture</a> ·
  <a href="docs/cordis-paradigm.md">Cordis Paradigm</a> ·
  <a href="docs/plugin-development.md">Plugin Guide</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

---

**Mizar** is a **39-crate Rust workspace** (`34` runtime/plugin crates + `5` pure core crates) powered by the [`cordis`](docs/cordis-paradigm.md) plugin microkernel ([`arXiv:2608.25512`](https://arxiv.org/abs/2608.25512)). A single `mizar` binary serves four first-class execution modes over the same routing, context-engineering, tool-execution, and JSONL persistence spine.

## One Runtime, Four Modes

| Mode | Command | Target Use Case | Key Capabilities |
| :--- | :--- | :--- | :--- |
| **TUI Workbench** | `mizar` | Interactive coding, refactoring & code review | Fullscreen TUI, native Mermaid previews, OSC 8 hyperlinks, auto-scrolling mouse selection, `!`/`!!` local Bash, `@file` mentions, `/tree`, `/trace` |
| **Headless CLI** | `mizar exec` | CI pipelines, eval harnesses & automation | Text, single JSON (`--output-format json`) or live NDJSON (`--json`), `--trace-out`, `--timeout`, `--isolated`, deterministic exit codes |
| **Bridge Host** | `mizar bridge` | Desktop apps & multi-session runtimes ([`@moguw/mizar-sdk`](sdk/ts/)) | Stdio NDJSON JSON-RPC 2.0 (`v3.0`): 53 RPCs, 25 events, reverse `tool.invoke` / `yieldTurn`, `turn.steer`, per-session `cwd`/`env` & `secretEnv` redaction |
| **ACP v2 Host** | `mizar acp` | ACP-compatible IDEs & editors | Native Agent Client Protocol v2 (`protocolVersion: 2`), `configOptions` (`mode`/`model`/`thought_level`), `ReplayGate`, permission prompts, per-session MCP |

## Quick Start

### Install Prebuilt Binary

Install the prebuilt binary on macOS (Apple Silicon) or Linux (`x86_64` / `arm64`) from [GitHub Releases](https://github.com/Mieluoxxx/Mizar/releases):

```sh
curl -fsSL https://raw.githubusercontent.com/Mieluoxxx/Mizar/main/scripts/install.sh | sh
```

On a fresh install, the script creates starter coding instructions and installs or verifies `rg` and `fd`. It preserves existing settings and instructions.

### Upgrading an existing installation

`mizar update` updates the binary and leaves your configuration untouched. If you want the new installer defaults, follow these steps in `~/.mizar` (or `$MIZAR_HOME` if set).

1. `codemode` is always enabled by default; optionally set `"codemode": { "onlyMode": true }` in `settings.json` (or toggle it in `/settings` → `Run`) to hide direct tool declarations. Restored sessions keep their recorded `ActiveTools` snapshot (use `--tools +codemode` if missing, and note `onlyMode` does not override explicit `excludeTools`). If your hooks rely on per-tool `PreToolUse`, check `hooks.runNestedToolCalls` (nested calls are skipped by default).
2. Review the `# Working with Mizar` section in [the installer](scripts/install.sh) and copy any guidance you want into `AGENTS.md`.
3. Run `mizar install-tools` to install or verify `rg` and `fd`.

In air-gapped environments, set `MIZAR_OFFLINE=1` to skip downloads. `MIZAR_SKIP_VERSION_CHECK=1` disables automatic version checks.

### Run Immediately

```sh
# 1. Keyless offline TUI demo (no API credentials required)
# Linux virtual consoles default to English; override with MIZAR_TUI_LANG=en|zh
mizar --mock --read-only

# 2. Connect directly with a provider API key
export DEEPSEEK_API_KEY="sk-..."   # also supports OPENAI_API_KEY / ANTHROPIC_API_KEY / OPENROUTER_API_KEY
mizar -C /path/to/repo

# 3. Headless single-turn execution with live NDJSON & structured trace export
mizar exec --json --trace-out trace.json -C /path/to/repo "Summarize workspace layout"

# 4. Start as a Bridge v3 or ACP v2 host
mizar bridge --tools-mode coding -C /path/to/repo
mizar acp -C /path/to/repo
```

> Missing model configuration fails fast instead of silently entering mock mode. Pass `--mock` explicitly for offline demos, or build without the demo adapter using `cargo build -p mizar-tui --no-default-features`.

### Build from Source

Requires **Rust 1.98.0+** (Edition 2024, pinned in [`rust-toolchain.toml`](rust-toolchain.toml)):

```sh
cargo install --locked --path crates/mizar-tui
# Or run directly from the workspace
cargo run -p mizar-tui --bin mizar -- --mock --read-only
```

## Core Capabilities

### Cordis Microkernel & Hot Composability
- Built on [`cordis`](docs/cordis-paradigm.md) with revertible effects (`ctx.effect`), reactive dependency injection (`inject` / `provide`), realm isolation (`isolate`), and two-phase unload barriers (`L-Unload`).
- Toggle 11 optional runtime modules and 12 host/TUI extensions live via `/settings` or `disabledPlugins`, and hot-reload model routes or MCP servers without restarting.

### KV-Cache-First Context Engineering & Segment Handoff
- Strict prompt-prefix stability across OpenAI Completions, OpenAI Responses, and Anthropic Messages adapters (`cache_control` breakpoints, `developer` role alignment, and 20 `compat` flags).
- Startup-static `AGENTS.md` / `CLAUDE.md` discovery (`64 KiB` budget, furthest-ancestor eviction) and progressive `<available_skills>` (`SKILL.md` `<location>` pointers + `/<skill>` expansion).
- **`mizar-handoff`** replaces sidecar summarization with out-of-band warm-prefix handoffs (appending a private schema only during handoff calls): hot-cache-aware tail pruning (`8k` warm suffix), `75%` `softTriggerRatio` auto-budget handoffs (subagents locally emergency-seal at `90%` `hardTriggerRatio`), `60`-minute 0-LLM `IdleSeal`, 0-LLM overflow recovery, `session://current` segment recall, and post-handoff stale-write guards.

### Lean Tools, Background Jobs, MCP & QuickJS `codemode`
- `MinimalCoding` exposes `read`, `bash`, `edit`, and `write` by default (keeping `grep` and `find` dormant until requested or in `--read-only`).
- **Session-scoped background jobs (`mizar-jobs`)**: `bash` and `job.wait` take `timeoutMs` in milliseconds. `bash` supports `allowFailure`, `background: true`, and `yieldMs`, paired with the `job` tool (`list` / `status` / `read` / `wait` with literal `match` & steer interruption / `kill`). See [`docs/background-jobs.md`](docs/background-jobs.md).
- **MCP & always-on `codemode`**: Connect stdio and Streamable HTTP/SSE MCP servers (including resources) via `mcp.json`, discover lazily via BM25 `tool_search`, or chain/filter tools inside the built-in `rquickjs` sandbox (`api()`, `print()`, `console.log()`, transactional `store()`/`load()`, and structured failure receipts with archived logs). Toggle `codemode.onlyMode` live in `/settings`.

### Terminal-Native Workbench & Built-In Profiler
- Fullscreen TUI built on `ratatui` + sync `termina`, featuring virtualized Markdown, native Mermaid previews via `merman-core` + `merman-ascii` (12 diagram types including `flowchart`, `sequence`, `state`, `class`, `er`, `pie`, `gantt`, `gitGraph`, `mindmap`, `timeline`, `xychart`, `kanban`; `F3` toggle source/preview, `F4` copy source), paired OSC 8 clickable hyperlinks, pane-scoped mouse selection with bidirectional auto-scroll & `Shift+Click`, tabbed `?` / `/help` quick reference, `!` / `!!` local Bash, `@file` fuzzy mentions, 6 built-in themes, and 25 slash commands including `/jobs` and `/reload`.
- Real-time calibrated TPS throughput ledger, `/tree` lossless session branching, and `/trace` (`Ctrl+T`) full-screen 3-lane profiler (WaveBand + Timeline/Hotspots + Inspector).

### Multi-Session Isolation, Persistence & Security
- Tolerant append-only JSONL sessions (`~/.mizar/sessions/<encoded-cwd>/...`) with content-addressed SHA-256 image blobs, OS `flock` single-writer leases, `.jsonl.offsets-v3` cold-read indexes, and crash-safe orphan `tool_call` healing.
- Orthogonal safety guards: `restrictToWorkspace` (40-hop symlink-safe path scoping), `--approve` / `/approval ask` (per-argument read-only check for `job`), `--read-only`, kernel-level `secretEnv` redaction (`[secret:<KEY>]`) across tool output and background job logs, and end-to-end `traceId` diagnostics.

## Workspace Architecture

Mizar enforces two strict compile-time dependency firewalls across its **39 crates**:

| Layer | Crates | Role |
| :--- | :--- | :--- |
| **L1 · Hosts & Spine** (`5`) | `mizar-tui`, `mizar-bridge`, `mizar-acp`, `mizar-client`, `mizar-agent-spine` | Binary CLI (`exec`/`bridge`/`acp`), terminal-free embeddable runtimes, and `spinePlugins` controller (9 Cargo features) |
| **L2 · Loop, Trace & Storage** (`4`) | `mizar-agent-loop`, `mizar-trajectory`, `mizar-session-jsonl`, `mizar-session-title` | Streaming agent loop, trajectory profiler + `RepeatToolGuard`, JSONL + `flock` persistence, async titles |
| **L3 · Tools, Jobs, Plugins & Context** (`13`) | `mizar-tools-coding`, `mizar-jobs`, `mizar-tool-search`, `mizar-codemode`, `mizar-mcp`, `mizar-skills`, `mizar-instructions`, `mizar-model-prompts`, `mizar-hooks`, `mizar-plugins`, `mizar-subagent`, `mizar-schedule`, `mizar-handoff` | Protected built-in `codemode` & `handoff`, coding tools, background jobs, MCP, skills, instructions, model prompts, external hooks, Agent Plugins (incl. QuickJS), subagents & schedules |
| **L4 · Core Services & LLM** (`11`) | `mizar-llm`, `mizar-session`, `mizar-system-prompt`, `mizar-tools`, `mizar-llm-{http,retry,router,completions,responses,messages,mock}` | Core service traits, shared HTTP/SSE transport, multi-provider router, and protocol adapters |
| **L5 · Microkernel** (`1`) | `cordis` | `Context`, `Fiber` lifecycle FSM, LIFO `ctx.effect`, `isolate` realms, and 5 event dispatch modes |
| **Pure Core Island** (`5`) | `mizar-client-core`, `mizar-tui-ui`, `mizar-trajectory-core`, `mizar-image`, `mizar-llm-types` | Zero async/heavy runtime dependencies (`tokio`, `cordis`, `reqwest`, `rquickjs` forbidden) |

> **Zero-Terminal Host Boundary**: `mizar-client`, `mizar-client-core`, `mizar-bridge`, and `mizar-acp` never depend on `ratatui`, `termina`, or `mizar-tui-ui`, keeping desktop embedding and headless protocol hosts completely decoupled from terminal I/O.

## Documentation & Development

- **Online Handbook**: [English](https://mieluoxxx.github.io/Mizar/en/) · [中文文档](https://mieluoxxx.github.io/Mizar/) (built from [`site/`](site/) via Astro + Pagefind)
  ```sh
  pnpm --dir site install --frozen-lockfile
  pnpm --dir site dev
  ```
- **Architecture & Guides**:
  - [`docs/plugins.md`](docs/plugins.md) — Complete 39-crate manifest, service contracts & config reference
  - [`docs/cordis-paradigm.md`](docs/cordis-paradigm.md) — Cordis formal invariants (`arXiv:2608.25512`) & source mapping
  - [`docs/plugin-development.md`](docs/plugin-development.md) — Native Rust Cordis plugin authoring & replacement guide
  - [`docs/background-jobs.md`](docs/background-jobs.md) — Session-scoped background job runtime design
  - [`docs/stories.md`](docs/stories.md) — Black-box user stories for real-terminal and binary acceptance
- **TypeScript SDK**: [`sdk/ts/`](sdk/ts/) (`@moguw/mizar-sdk`, zero runtime dependencies, published to npm and as `mizar-sdk-<tag>.tgz` on GitHub Releases)
- **Contributing & Verification**: See [`CONTRIBUTING.md`](CONTRIBUTING.md) and [`AGENTS.md`](AGENTS.md). Before opening a PR, run the workspace static gates:
  ```sh
  python3 scripts/lint-arch.py
  cargo check --locked -p mizar-agent-spine --no-default-features --all-targets
  cargo fmt --all -- --check
  cargo clippy --locked --workspace --all-targets -- -D warnings
  ```

## License

[MIT](LICENSE)
