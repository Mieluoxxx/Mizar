# Contributing to Mizar

English and Chinese contributions are welcome. 中文 Issue 和 PR 都欢迎。

- [Report a bug or request a feature](https://github.com/Mieluoxxx/Mizar/issues/new/choose). For bugs, include the Mizar version, platform, and a minimal reproduction. Redact secrets and private session data.
- For development setup, see the [architecture and development guide](site/src/content/docs/en/architecture.mdx). For repository constraints and architecture, see [AGENTS.md](AGENTS.md) and [docs/plugins.md](docs/plugins.md).
- Keep each PR focused, describe the problem and the change, and record the checks you ran. Prefer a `type(scope): summary` title that tells readers what changed.

Run the static checks with the Rust toolchain pinned in `rust-toolchain.toml` (behavior is verified via user stories in [`docs/stories.md`](docs/stories.md) rather than Rust test suites):

```sh
python3 scripts/lint-arch.py
cargo check --locked -p mizar-agent-spine --no-default-features --all-targets
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
```

For changes to `site/`, use Node.js 24 and pnpm 12, as in the docs workflow:

```sh
pnpm --dir site install --frozen-lockfile
pnpm --dir site build
```

For changes to `sdk/ts/`, run the TypeScript SDK gates from CI:

```sh
pnpm --dir sdk/ts install --frozen-lockfile
pnpm --dir sdk/ts typecheck
pnpm --dir sdk/ts build
```
