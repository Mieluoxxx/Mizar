#!/usr/bin/env python3
"""Workspace architecture and engineering-convention linter for Mizar.

Enforces the hard boundaries documented in AGENTS.md using Python stdlib only
(no third-party packages required).
"""

from __future__ import annotations

from collections import deque
import json
from pathlib import Path
import re
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parent.parent
CRATES_DIR = ROOT / "crates"

BANNED_CRATES = {
    "anyhow",
    "crossterm",
    "lazy_static",
    "once_cell",
    "async-trait",
}

ZERO_ASYNC_CRATES = {
    "mizar-client-core",
    "mizar-tui-ui",
    "mizar-llm-types",
    "mizar-trajectory-core",
    "mizar-image",
}
ZERO_ASYNC_FORBIDDEN = {"tokio", "cordis", "reqwest", "rquickjs"}

ZERO_TUI_CRATES = {
    "mizar-client",
    "mizar-client-core",
    "mizar-bridge",
    "mizar-acp",
}
ZERO_TUI_FORBIDDEN = {"ratatui", "termina", "mizar-tui-ui"}

CORE_CRATES = {
    "cordis",
    "mizar-llm-types",
    "mizar-llm",
    "mizar-llm-http",
    "mizar-llm-retry",
    "mizar-session",
    "mizar-system-prompt",
    "mizar-tools",
    "mizar-agent-loop",
}

UPPER_CRATES = {
    "mizar-handoff",
    "mizar-skills",
    "mizar-instructions",
    "mizar-model-prompts",
    "mizar-jobs",
    "mizar-subagent",
    "mizar-schedule",
    "mizar-tools-coding",
    "mizar-codemode",
    "mizar-tool-search",
    "mizar-mcp",
    "mizar-hooks",
    "mizar-plugins",
    "mizar-session-jsonl",
    "mizar-session-title",
    "mizar-trajectory",
    "mizar-agent-spine",
    "mizar-client-core",
    "mizar-client",
    "mizar-bridge",
    "mizar-acp",
    "mizar-tui-ui",
    "mizar-tui",
}

PUB_STATIC_RE = re.compile(r"^\s*pub\s+static\b")
TEST_ATTR_RE = re.compile(r"^\s*#\s*\[\s*(?:cfg\s*\(\s*test\s*\)|(?:tokio::)?test)\b")


def rel(path: Path) -> str:
    return path.relative_to(ROOT).as_posix()


def load_toml(path: Path) -> dict:
    return tomllib.loads(path.read_text(encoding="utf-8"))


def iter_dep_sections(manifest: dict):
    for section in ("dependencies", "build-dependencies", "dev-dependencies"):
        deps = manifest.get(section)
        if isinstance(deps, dict):
            yield section, deps
    targets = manifest.get("target")
    if isinstance(targets, dict):
        for target_cfg, target_table in targets.items():
            if not isinstance(target_table, dict):
                continue
            for section in ("dependencies", "build-dependencies", "dev-dependencies"):
                deps = target_table.get(section)
                if isinstance(deps, dict):
                    yield f"target.{target_cfg}.{section}", deps


def check_manifests(errors: list[str]) -> None:
    root_manifest = load_toml(ROOT / "Cargo.toml")
    ws_deps = root_manifest.get("workspace", {}).get("dependencies", {})
    for dep_name in sorted(set(ws_deps) & BANNED_CRATES):
        errors.append(
            f"[banned-crate] Cargo.toml: `[workspace.dependencies]` must not include `{dep_name}`"
        )

    for manifest_path in sorted(CRATES_DIR.glob("*/Cargo.toml")):
        data = load_toml(manifest_path)
        display = rel(manifest_path)

        lints = data.get("lints")
        if not (isinstance(lints, dict) and lints.get("workspace") is True):
            errors.append(
                f"[workspace-lints] {display}: missing `[lints] workspace = true`"
            )

        for section, deps in iter_dep_sections(data):
            if section.endswith("dev-dependencies") and deps:
                errors.append(
                    f"[no-rust-tests] {display}: `[{section}]` is forbidden (no Rust test code)"
                )
            for dep_name, spec in deps.items():
                if dep_name in BANNED_CRATES:
                    errors.append(
                        f"[banned-crate] {display}: `[{section}]` must not depend on `{dep_name}`"
                    )
                if not (isinstance(spec, dict) and spec.get("workspace") is True):
                    errors.append(
                        f"[workspace-dep] {display}: `[{section}].{dep_name}` must use `{{ workspace = true }}`"
                    )


def shortest_path(
    start_id: str,
    target_names: set[str],
    pkgs: dict[str, dict],
    adj: dict[str, list[str]],
) -> list[str] | None:
    visited = {start_id}
    queue: deque[tuple[str, list[str]]] = deque([(start_id, [pkgs[start_id]["name"]])])
    while queue:
        cur, path = queue.popleft()
        for dep_id in adj.get(cur, []):
            dep_name = pkgs[dep_id]["name"]
            if dep_name in target_names:
                return path + [dep_name]
            if dep_id not in visited:
                visited.add(dep_id)
                queue.append((dep_id, path + [dep_name]))
    return None


def check_dependency_graph(errors: list[str]) -> None:
    proc = subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        errors.append(
            f"[metadata] failed to run `cargo metadata --locked`: {proc.stderr.strip()}"
        )
        return

    meta = json.loads(proc.stdout)
    pkgs = {pkg["id"]: pkg for pkg in meta["packages"]}
    ws_members = {pkgs[pid]["name"]: pid for pid in meta["workspace_members"]}
    adj: dict[str, list[str]] = {}
    for node in meta["resolve"]["nodes"]:
        adj[node["id"]] = [dep["pkg"] for dep in node.get("deps", [])]

    def check_rule(rule: str, sources: set[str], forbidden: set[str]) -> None:
        for name in sorted(sources):
            pid = ws_members.get(name)
            if pid is None:
                continue
            for target in sorted(forbidden):
                chain = shortest_path(pid, {target}, pkgs, adj)
                if chain is not None:
                    errors.append(
                        f"[{rule}] `{name}` must not depend on `{target}`: {' -> '.join(chain)}"
                    )

    check_rule("compile-isolation/zero-async", ZERO_ASYNC_CRATES, ZERO_ASYNC_FORBIDDEN)
    check_rule("compile-isolation/zero-tui", ZERO_TUI_CRATES, ZERO_TUI_FORBIDDEN)
    check_rule("layer-direction/core-to-upper", CORE_CRATES, UPPER_CRATES)


def check_source_tree(errors: list[str]) -> None:
    if (ROOT / "tests").exists():
        errors.append("[no-rust-tests] tests/: top-level Rust test directory is forbidden")

    for crate_dir in sorted(CRATES_DIR.iterdir()):
        if not crate_dir.is_dir():
            continue
        tests_dir = crate_dir / "tests"
        if tests_dir.exists():
            errors.append(
                f"[no-rust-tests] {rel(tests_dir)}/: Rust integration test directory is forbidden"
            )

    for rs_path in sorted(CRATES_DIR.rglob("*.rs")):
        display = rel(rs_path)
        if rs_path.name == "mod.rs":
            errors.append(
                f"[no-mod-rs] {display}: `mod.rs` is forbidden; use `foo.rs` + `foo/bar.rs`"
            )

        in_block_comment = False
        for lineno, line in enumerate(
            rs_path.read_text(encoding="utf-8").splitlines(), start=1
        ):
            stripped = line.strip()
            if in_block_comment:
                if "*/" in stripped:
                    in_block_comment = False
                continue
            if stripped.startswith("/*"):
                if "*/" not in stripped:
                    in_block_comment = True
                continue
            if stripped.startswith("//"):
                continue

            if PUB_STATIC_RE.match(line):
                errors.append(
                    f"[no-pub-static] {display}:{lineno}: avoid cross-crate `pub static` state; coordinate via Cordis `Context`"
                )
            if TEST_ATTR_RE.match(line):
                errors.append(
                    f"[no-rust-tests] {display}:{lineno}: Rust test attributes are forbidden (use docs/stories.md)"
                )


def main() -> int:
    errors: list[str] = []
    check_manifests(errors)
    check_dependency_graph(errors)
    check_source_tree(errors)

    if errors:
        print(f"mizar architecture lint failed ({len(errors)} issue(s)):", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print("mizar architecture lint passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
