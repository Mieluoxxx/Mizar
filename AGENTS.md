# AGENTS.md

Mizar 是 Rust 编写的终端 AI 编程 Agent（微内核 `cordis` + 多 crate 插件装配）。设计理论与不变量见 [docs/cordis-paradigm.md](docs/cordis-paradigm.md)（arXiv:2608.25512 释义），架构与模块目录按需查 [docs/plugins.md](docs/plugins.md)，本文件只记**全局硬边界与反直觉约束**。

## 架构边界

- **坚守 Cordis 范式**：改动 `crates/cordis`、插件生命周期或装配拓扑前先读 [docs/cordis-paradigm.md](docs/cordis-paradigm.md)；禁止重演 `v0.2.2`（拍扁 crate / 删除 `cordis` 退回静态装配）。
- **模块与插件边界**：跨 crate 仅依赖公开契约，不得暴露内部实现、绕过 `Context` 跨插件直连，或让核心层反向依赖上层插件；禁止跨 crate `pub static` 状态，插件间运行时协作统一通过 Cordis 服务注入（`inject` / `try_inject`）与事件完成。
- **编译隔离边界**：`mizar-client-core`、`mizar-tui-ui`、`mizar-llm-types`、`mizar-trajectory-core`、`mizar-image` 禁止引入 `tokio` / `cordis` / `reqwest` / `rquickjs`；`mizar-client`、`mizar-client-core`、`mizar-bridge`、`mizar-acp` 禁止引入 `ratatui` / `termina` / `mizar-tui-ui`。
- **Workspace 依赖**：新增依赖统一进根 `Cargo.toml` 的 `[workspace.dependencies]`，子 crate 写 `{ workspace = true }` 并带 `[lints] workspace = true`。
- **代码约定**：禁止 `mod.rs`（统一用 `foo.rs` + `foo/bar.rs`）；注释只写原因、约束或坑点，禁止复述代码的无意义注释；公共错误用 `thiserror` 与 `cordis::BoxError`，全局惰性初始化用标准库 `LazyLock` / `OnceLock`，终端后端用 `termina`——禁止引入 `anyhow`、`crossterm`、`lazy_static`、`once_cell`、`async-trait` 等老旧或冗余 crate，插件内优先用 `try_plugin` / `try_inject` / `try_scope` 而非 panic 版本（`clippy.toml` 禁用 `Context::plugin` / `inject` / `scope`）。
- **文档同步**：改 crate 结构 / `inject` / 服务名时同步更新 [docs/plugins.md](docs/plugins.md)。

## 验证策略

**禁止编写任何测试代码**：不建 `tests/`，不写 `#[cfg(test)]`，不加 `[dev-dependencies]`。

- **静态门禁**：`scripts/lint-arch.py` 校验依赖图、workspace 依赖与 `[lints]`、编译隔离和源码结构（禁 `tests/`、`#[cfg(test)]`、`mod.rs`、`pub static`）；结构、类型、feature 组合与 lint 由 `rustc`、workspace clippy lints（`mod_module_files`、`disallowed_methods`、`disallowed_types`、`disallowed_macros`、`undocumented_unsafe_blocks`）和 `clippy -D warnings` 兜底。
- **行为验收只写用户故事**（见 [docs/stories.md](docs/stories.md)）：UI 交互交给 Computer Use 在真实终端实操验收，代码与 CLI 行为交给独立上下文的 Agent 实跑验证。
- 新增核心能力或修完真坑时，只增补/更新对应用户故事（写清执行方、前置条件、操作步骤与可观测验收结果）。

## CI 与提交

CI 门禁（clippy warning 即失败）：

```sh
python3 scripts/lint-arch.py
cargo check --locked -p mizar-agent-spine --no-default-features --all-targets
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
```

改动 `sdk/ts/` 时还需通过 TypeScript SDK 门禁（Node.js 24、pnpm 12）：

```sh
pnpm --dir sdk/ts install --frozen-lockfile
pnpm --dir sdk/ts typecheck
pnpm --dir sdk/ts build
```

### 提交、PR 与 Issue 规范（`scripts/lint-meta.py` 门禁）

- **Commit**：标题遵循 `type(scope): summary`（`feat` / `fix` / `docs` / `chore` / `refactor` / `perf` / `test` / `ci` / `build` / `style` / `revert`，支持多 scope 如 `fix(a,b)` 与破坏性标记 `!`，≤ 100 字符）；正文必须含非空 `Verified:` 段，仅列实际跑过的命令与结果（未测写 `Not tested` 或 `- Not run: ...`）；禁止 AI 署名。可选启用本地钩子：`git config core.hooksPath .githooks`。
- **PR**：标题同 Commit 规则；正文必须含非空 `## What`、`## Why`、`## Verified` 三段（去 HTML 注释后校验）；一个 PR 只做一件事；禁止 AI 署名。关联 issue 用 `Fixes #123`。
- **Issue**：使用 `.github/ISSUE_TEMPLATE/{bug,feature}.yml`，标题 ≥ 5 字符、正文（去 HTML 注释后）≥ 10 字符，贴日志前脱敏。
- 本地校验：

```sh
python3 scripts/lint-meta.py commit --range origin/main..HEAD
python3 scripts/lint-meta.py pr --title "<title>" --body-file <file>
python3 scripts/lint-meta.py issue --title "<title>" --body-file <file>
```
