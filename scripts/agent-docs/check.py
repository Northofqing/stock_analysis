#!/usr/bin/env python3
"""Contract checks for agent-facing text.

Markdown that an agent loads is executable input: a dangling path, a dead env
key, or a count copied from code becomes a wrong action. Each check below
replaces a sentence that would otherwise have to be maintained by hand.

Checks
  1 link        relative links in always/entry docs resolve
  2 path        repo paths named in those docs exist
  3 env         every key documented in .env.example is referenced by src/
  4 budget      always-loaded docs stay under the context budget
  5 count       no hand-copied PushKind/catalog cardinality in always docs
  6 skill       every local SKILL.md has name==dir and a bounded description

Usage: python3 scripts/agent-docs/check.py [--root DIR] [--json PATH]
Exit: 0 clean, 1 violations, 2 usage.
"""

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

ALWAYS = ("AGENTS.md", "CLAUDE.md")
ENTRY = ("README.md",)
LINKED = ALWAYS + ENTRY
BUDGET_BYTES = 8192
SKILL_ROOTS = (".agents/skills", ".cursor/skills")
DESCRIPTION_LIMIT = 1024

# Cardinalities copied from code go stale silently; the tests own them.
FORBIDDEN = (
    (re.compile(r"\d+\s*个\s*PushKind"), "PushKind cardinality"),
    (re.compile(r"catalog\s*\d+\s*kinds", re.IGNORECASE), "catalog cardinality"),
    (re.compile(r"\d+\s*kind[s]?\s*/\s*\d+\s*row", re.IGNORECASE), "catalog row count"),
)

PATH_TOKEN = re.compile(r"`([^`\s]+)`")
MARKDOWN_LINK = re.compile(r"\[[^\]]*\]\(([^)\s]+)\)")
REPO_PATH = re.compile(r"^(scripts|tools|src|config|contracts|tests|migrations|docs)/[\w./-]+$")
ENV_KEY = re.compile(r"^#?\s*([A-Z][A-Z0-9_]{2,})=", re.MULTILINE)


class Report:
    def __init__(self):
        self.rows = []

    def fail(self, check, subject, detail):
        self.rows.append({"check": check, "subject": subject, "detail": detail})

    def ok(self, check, subject, detail=""):
        self.rows.append({"check": check, "subject": subject, "detail": detail, "pass": True})

    @property
    def violations(self):
        return [r for r in self.rows if not r.get("pass")]

    def print(self):
        for row in self.violations:
            print(f"FAIL {row['check']:8} {row['subject']}: {row['detail']}")
        for row in self.rows:
            if row.get("pass") and row["detail"]:
                print(f"ok   {row['check']:8} {row['subject']}: {row['detail']}")
        print(f"\n{len(self.violations)} violation(s), {len(self.rows)} check(s)")


def read(root: Path, rel: str) -> str:
    return (root / rel).read_text(encoding="utf-8")


def tracked_paths(root: Path):
    """Paths known to git. None means "not a checkout, check everything"."""
    try:
        out = subprocess.run(
            ["git", "-C", str(root), "ls-files", "-z"],
            capture_output=True,
            check=True,
        ).stdout
    except (OSError, subprocess.CalledProcessError):
        return None
    return {entry.decode("utf-8", "replace") for entry in out.split(b"\0") if entry}


def out_of_scope(root: Path, tracked, resolved: Path) -> bool:
    """A target git does not track cannot exist in CI; do not fail on it.

    docs/ is gitignored, so a local checkout has files a clean checkout does
    not. Only the versioned surface is a contract.
    """
    if tracked is None:
        return False
    try:
        rel = resolved.relative_to(root).as_posix()
    except ValueError:
        return False
    return rel not in tracked


def check_links(root: Path, report: Report):
    tracked = tracked_paths(root)
    for rel in LINKED:
        text = read(root, rel)
        base = (root / rel).parent
        for target in MARKDOWN_LINK.findall(text):
            if target.startswith(("http://", "https://", "#", "mailto:")):
                continue
            path = target.split("#")[0]
            if not path:
                continue
            resolved = (base / path).resolve()
            if resolved.exists():
                report.ok("link", rel, path)
            elif out_of_scope(root, tracked, resolved):
                report.ok("link", rel, f"{path} (untracked)")
            else:
                report.fail("link", rel, f"missing target {path}")


def check_paths(root: Path, report: Report):
    tracked = tracked_paths(root)
    for rel in LINKED:
        text = read(root, rel)
        for token in PATH_TOKEN.findall(text):
            token = token.rstrip(".,:;")
            if not REPO_PATH.match(token):
                continue
            resolved = (root / token).resolve()
            if resolved.exists():
                report.ok("path", rel, token)
            elif out_of_scope(root, tracked, resolved):
                report.ok("path", rel, f"{token} (untracked)")
            else:
                report.fail("path", rel, f"named repo path does not exist: {token}")


def check_env(root: Path, report: Report):
    documented = set(ENV_KEY.findall(read(root, ".env.example")))
    source = []
    for path in (root / "src").rglob("*.rs"):
        source.append(path.read_text(encoding="utf-8", errors="ignore"))
    blob = "\n".join(source)
    # Families like LLM_ROLE_<NAME> are read with strip_prefix, never as a literal.
    families = set(re.findall(r'strip_prefix\(\s*"([A-Z][A-Z0-9_]*_)"', blob))
    for key in sorted(documented):
        if key in blob or any(key.startswith(prefix) for prefix in families):
            report.ok("env", key)
        else:
            report.fail("env", key, ".env.example documents a key no Rust source reads")
    report.ok("env", ".env.example", f"{len(documented)} documented keys")


def check_budget(root: Path, report: Report):
    total = sum((root / rel).stat().st_size for rel in ALWAYS)
    if total > BUDGET_BYTES:
        report.fail("budget", "AGENTS.md+CLAUDE.md", f"{total} > {BUDGET_BYTES} bytes")
    else:
        report.ok("budget", "AGENTS.md+CLAUDE.md", f"{total}/{BUDGET_BYTES} bytes")


def check_counts(root: Path, report: Report):
    for rel in ALWAYS:
        for lineno, line in enumerate(read(root, rel).splitlines(), 1):
            for pattern, label in FORBIDDEN:
                if pattern.search(line):
                    report.fail("count", f"{rel}:{lineno}", f"{label} copied by hand: {line.strip()}")


def check_skills(root: Path, report: Report):
    for skill_root in SKILL_ROOTS:
        base = root / skill_root
        if not base.is_dir():
            continue
        for skill in sorted(p for p in base.iterdir() if p.is_dir()):
            manifest = skill / "SKILL.md"
            if not manifest.is_file():
                report.fail("skill", f"{skill_root}/{skill.name}", "missing SKILL.md")
                continue
            text = manifest.read_text(encoding="utf-8", errors="ignore")
            match = re.match(r"^---\n(.*?)\n---", text, re.DOTALL)
            if not match:
                report.fail("skill", f"{skill_root}/{skill.name}", "missing YAML frontmatter")
                continue
            front = match.group(1)
            name = re.search(r"^name:\s*(.+)$", front, re.MULTILINE)
            description = re.search(r"^description:\s*(.+)$", front, re.MULTILINE)
            if not name or name.group(1).strip().strip('"') != skill.name:
                report.fail("skill", f"{skill_root}/{skill.name}",
                            f"frontmatter name mismatch: {name.group(1).strip() if name else 'absent'}")
            if not description or not description.group(1).strip():
                report.fail("skill", f"{skill_root}/{skill.name}", "empty description")
            elif len(description.group(1)) > DESCRIPTION_LIMIT:
                report.fail("skill", f"{skill_root}/{skill.name}",
                            f"description {len(description.group(1))} > {DESCRIPTION_LIMIT} chars")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    root = args.root.resolve()
    report = Report()
    for check in (check_links, check_paths, check_env, check_budget, check_counts, check_skills):
        check(root, report)
    report.print()
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report.rows, ensure_ascii=False, indent=2) + "\n")
    return 1 if report.violations else 0


if __name__ == "__main__":
    sys.exit(main())
