#!/usr/bin/env python3
"""Commit, Pull Request, and Issue metadata linter for Mizar.

Enforces the repository conventions documented in AGENTS.md using Python
stdlib only (no third-party packages required).
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys

CONVENTIONAL_TYPES = (
    "feat",
    "fix",
    "docs",
    "chore",
    "refactor",
    "perf",
    "test",
    "ci",
    "build",
    "style",
    "revert",
)

SUBJECT_RE = re.compile(
    rf"^(?:{'|'.join(CONVENTIONAL_TYPES)})(?:\([a-z0-9_.,/-]+\))?!?: \S.*$"
)
MAX_SUBJECT_LEN = 100

SKIP_SUBJECT_PREFIXES = ("Merge ", "Revert ", "fixup! ", "squash! ")
HTML_COMMENT_RE = re.compile(r"<!--.*?-->", re.DOTALL)
SECTION_RE = re.compile(r"^##\s+(.+?)\s*$", re.MULTILINE)
VERIFIED_HEADER_RE = re.compile(r"^(?:##\s+Verified\b|Verified:)\s*(.*)$", re.MULTILINE)
AI_ATTRIBUTION_RE = re.compile(
    r"(?:^\s*co-authored-by:\s*.*(?:claude|codex|cursor|copilot|gemini|antigravity|chatgpt|gpt-\d|\bllm\b|ai\s+assistant))"
    r"|(?:generated\s+(?:by|with)\s+(?:claude|codex|cursor|copilot|gemini|antigravity|chatgpt|an?\s+ai\b))",
    re.IGNORECASE | re.MULTILINE,
)

REQUIRED_PR_SECTIONS = ("What", "Why", "Verified")
MIN_ISSUE_TITLE_LEN = 5
MIN_ISSUE_BODY_LEN = 10
ZERO_SHA = "0" * 40


def strip_comments(text: str) -> str:
    return HTML_COMMENT_RE.sub("", text)


def is_bot_actor(name_or_login: str) -> bool:
    lower = name_or_login.strip().lower()
    return lower.endswith("[bot]") or lower in {"dependabot", "github-actions"}


def check_no_ai_attribution(text: str, label: str, errors: list[str]) -> None:
    match = AI_ATTRIBUTION_RE.search(text)
    if match:
        line = match.group(0).strip()
        errors.append(f"[{label}] AI attribution line is forbidden: {line!r}")


def check_subject(subject: str, label: str, errors: list[str]) -> None:
    if not subject:
        errors.append(f"[{label}] title/subject must not be empty")
        return
    if subject.startswith(SKIP_SUBJECT_PREFIXES):
        return
    if not SUBJECT_RE.match(subject):
        allowed = ", ".join(CONVENTIONAL_TYPES)
        errors.append(
            f"[{label}] title/subject must match `type(scope): summary` "
            f"(types: {allowed}): {subject!r}"
        )
    if len(subject) > MAX_SUBJECT_LEN:
        errors.append(
            f"[{label}] title/subject exceeds {MAX_SUBJECT_LEN} chars "
            f"({len(subject)}): {subject!r}"
        )


def check_commit_message(
    raw: str,
    *,
    label: str = "commit",
    author: str = "",
    require_verified: bool = True,
) -> list[str]:
    errors: list[str] = []
    if is_bot_actor(author):
        return errors

    lines = [
        line.rstrip("\r")
        for line in raw.splitlines()
        if not line.startswith("#")
    ]
    while lines and not lines[0].strip():
        lines.pop(0)
    if not lines:
        return [f"[{label}] commit message is empty"]

    subject = lines[0].strip()
    if subject.startswith(SKIP_SUBJECT_PREFIXES):
        return errors

    body = "\n".join(lines[1:])
    check_subject(subject, label, errors)
    check_no_ai_attribution(raw, label, errors)

    if require_verified:
        match = VERIFIED_HEADER_RE.search(body)
        if not match:
            errors.append(
                f"[{label}] body must include a `Verified:` section "
                "(list commands actually run, or `Verified: Not tested`)"
            )
        else:
            inline = match.group(1).strip()
            trailing = body[match.end() :].strip()
            if not inline and not trailing:
                errors.append(
                    f"[{label}] `Verified:` section must not be empty"
                )
    return errors


def extract_sections(markdown: str) -> dict[str, str]:
    matches = list(SECTION_RE.finditer(markdown))
    sections: dict[str, str] = {}
    for idx, match in enumerate(matches):
        name = match.group(1).strip()
        start = match.end()
        end = matches[idx + 1].start() if idx + 1 < len(matches) else len(markdown)
        sections[name] = markdown[start:end].strip()
    return sections


def check_pr(title: str, body: str, *, author: str = "") -> list[str]:
    errors: list[str] = []
    if is_bot_actor(author):
        return errors

    title = title.strip()
    check_subject(title, "pr", errors)
    cleaned_body = strip_comments(body)
    check_no_ai_attribution(cleaned_body, "pr", errors)

    sections = extract_sections(cleaned_body)
    for name in REQUIRED_PR_SECTIONS:
        content = sections.get(name)
        if content is None:
            errors.append(f"[pr] missing required section `## {name}`")
        elif not content.strip():
            errors.append(f"[pr] required section `## {name}` must not be empty")
    return errors


def check_issue(title: str, body: str, *, author: str = "") -> list[str]:
    errors: list[str] = []
    if is_bot_actor(author):
        return errors

    title = title.strip()
    if len(title) < MIN_ISSUE_TITLE_LEN:
        errors.append(
            f"[issue] title must be at least {MIN_ISSUE_TITLE_LEN} chars: {title!r}"
        )

    cleaned_body = strip_comments(body).strip()
    if len(cleaned_body) < MIN_ISSUE_BODY_LEN:
        errors.append(
            f"[issue] body must contain at least {MIN_ISSUE_BODY_LEN} non-comment chars"
        )
    return errors


def git_commits_in_range(rev_range: str) -> list[tuple[str, str, str]]:
    sep = "\x1e"
    field_sep = "\x1f"
    proc = subprocess.run(
        [
            "git",
            "log",
            "--no-merges",
            f"--format=%H{field_sep}%an{field_sep}%B{sep}",
            rev_range,
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"git log failed for {rev_range!r}: {proc.stderr.strip()}")
    items: list[tuple[str, str, str]] = []
    for chunk in proc.stdout.split(sep):
        chunk = chunk.strip("\n")
        if not chunk:
            continue
        parts = chunk.split(field_sep, 2)
        if len(parts) != 3:
            continue
        sha, author, msg = parts
        items.append((sha.strip(), author.strip(), msg))
    return items


def run_commit(args: argparse.Namespace) -> list[str]:
    if args.file:
        text = Path(args.file).read_text(encoding="utf-8")
        return check_commit_message(
            text,
            label="commit",
            require_verified=not args.no_require_verified,
        )
    if args.text is not None:
        return check_commit_message(
            args.text,
            label="commit",
            require_verified=not args.no_require_verified,
        )
    if args.rev_range:
        rev_range = args.rev_range
        if ".." in rev_range:
            left, right = rev_range.split("..", 1)
            if left == ZERO_SHA:
                rev_range = f"{right}~1..{right}"
        errors: list[str] = []
        for sha, author, msg in git_commits_in_range(rev_range):
            errors.extend(
                check_commit_message(
                    msg,
                    label=f"commit {sha[:7]}",
                    author=author,
                    require_verified=not args.no_require_verified,
                )
            )
        return errors
    raise RuntimeError("specify one of --file, --text, or --range")


def run_pr(args: argparse.Namespace) -> list[str]:
    if args.event:
        payload = json.loads(Path(args.event).read_text(encoding="utf-8"))
        pr = payload.get("pull_request") or {}
        title = pr.get("title") or ""
        body = pr.get("body") or ""
        author = (pr.get("user") or {}).get("login") or ""
        return check_pr(title, body, author=author)
    if args.title is None or args.body_file is None:
        raise RuntimeError("specify --event or both --title and --body-file")
    body = Path(args.body_file).read_text(encoding="utf-8")
    return check_pr(args.title, body, author=args.author or "")


def run_issue(args: argparse.Namespace) -> list[str]:
    if args.event:
        payload = json.loads(Path(args.event).read_text(encoding="utf-8"))
        issue = payload.get("issue") or {}
        title = issue.get("title") or ""
        body = issue.get("body") or ""
        author = (issue.get("user") or {}).get("login") or ""
        return check_issue(title, body, author=author)
    if args.title is None or args.body_file is None:
        raise RuntimeError("specify --event or both --title and --body-file")
    body = Path(args.body_file).read_text(encoding="utf-8")
    return check_issue(args.title, body, author=args.author or "")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_commit = sub.add_parser("commit", help="lint commit message(s)")
    p_commit.add_argument("--file", help="path to commit message file")
    p_commit.add_argument("--text", help="raw commit message text")
    p_commit.add_argument("--range", dest="rev_range", help="git revision range")
    p_commit.add_argument(
        "--no-require-verified",
        action="store_true",
        help="skip Verified: body check",
    )

    p_pr = sub.add_parser("pr", help="lint pull request title and body")
    p_pr.add_argument("--event", help="path to GitHub pull_request event JSON")
    p_pr.add_argument("--title", help="PR title")
    p_pr.add_argument("--body-file", help="path to PR body markdown file")
    p_pr.add_argument("--author", help="PR author login")

    p_issue = sub.add_parser("issue", help="lint issue title and body")
    p_issue.add_argument("--event", help="path to GitHub issues event JSON")
    p_issue.add_argument("--title", help="issue title")
    p_issue.add_argument("--body-file", help="path to issue body markdown file")
    p_issue.add_argument("--author", help="issue author login")

    return parser


def main() -> int:
    parser = build_parser()
    args = parser.parse_args()
    try:
        if args.command == "commit":
            errors = run_commit(args)
        elif args.command == "pr":
            errors = run_pr(args)
        elif args.command == "issue":
            errors = run_issue(args)
        else:
            raise RuntimeError(f"unknown command: {args.command}")
    except RuntimeError as exc:
        print(f"mizar meta lint error: {exc}", file=sys.stderr)
        return 2

    if errors:
        print(f"mizar meta lint failed ({len(errors)} issue(s)):", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(f"mizar meta lint passed ({args.command}).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
