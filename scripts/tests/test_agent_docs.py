#!/usr/bin/env python3
"""Positive controls for scripts/agent-docs/check.py.

A gate that cannot fail is decoration. Each case starts from a clean fixture and
introduces exactly one defect the check claims to catch.

Run: python3 -m unittest scripts.tests.test_agent_docs
"""

import shutil
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

CHECKER = Path(__file__).resolve().parents[1] / "agent-docs" / "check.py"

CLEAN = {
    "AGENTS.md": "# rules\n\nRun `scripts/verify-scope.sh --run`.\n",
    "CLAUDE.md": "# context\n\nSee [README](README.md).\n",
    "README.md": "# readme\n\nSee [context](CLAUDE.md).\n",
    ".env.example": "# STOCK_LIST=000001,600000\n# DATABASE_PATH=./data/x.db\n",
    "src/config.rs": 'fn main() { let _ = std::env::var("STOCK_LIST"); let _ = std::env::var("DATABASE_PATH"); }\n',
}


class AgentDocsCheckTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="agent-docs-"))
        for rel, content in CLEAN.items():
            path = self.root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)

    def tearDown(self):
        shutil.rmtree(self.root, ignore_errors=True)

    def run_check(self):
        return subprocess.run(
            ["python3", str(CHECKER), "--root", str(self.root)],
            capture_output=True,
            text=True,
        )

    def assert_fails(self, needle: str):
        result = self.run_check()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn(needle, result.stdout)

    def test_clean_fixture_passes(self):
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_dangling_link_fails(self):
        (self.root / "README.md").write_text("[gone](docs/missing.md)\n")
        self.assert_fails("missing target docs/missing.md")

    def test_nonexistent_repo_path_fails(self):
        (self.root / "CLAUDE.md").write_text("reads `config/absent.toml`\n")
        self.assert_fails("named repo path does not exist")

    def test_documented_but_unread_env_key_fails(self):
        with (self.root / ".env.example").open("a") as handle:
            handle.write("# LEGACY_SWITCH=1\n")
        self.assert_fails("no Rust source reads")

    def test_budget_overrun_fails(self):
        (self.root / "AGENTS.md").write_text("# rules\n" + "x" * 9000 + "\n")
        self.assert_fails("bytes")

    def test_hand_copied_cardinality_fails(self):
        (self.root / "CLAUDE.md").write_text("22 个 PushKind 已接线\n")
        self.assert_fails("PushKind cardinality")

    def test_skill_frontmatter_name_mismatch_fails(self):
        skill = self.root / ".agents/skills/example"
        skill.mkdir(parents=True)
        (skill / "SKILL.md").write_text(
            textwrap.dedent(
                """\
                ---
                name: other
                description: does a thing
                ---
                body
                """
            )
        )
        self.assert_fails("frontmatter name mismatch")


if __name__ == "__main__":
    unittest.main()
