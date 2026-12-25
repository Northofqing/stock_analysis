#!/usr/bin/env python3
"""The changed-path -> verification-command mapping in scripts/verify-scope.sh.

AGENTS.md used to spell this table out in prose; the table is now code, so the
cases below are the contract. They run against a throwaway git repo so they do
not touch the working tree.

Run: python3 -m unittest scripts.tests.test_verify_scope
"""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "verify-scope.sh"

FIXTURE_FILES = {
    "docs/readme.md": "doc\n",
    "src/risk/a.rs": "// risk\n",
    "src/bin/monitor/main.rs": "// monitor\n",
    "src/lib.rs": "// lib\n",
    "tests/ranking.rs": "// ranking\n",
    "Cargo.toml": "[package]\n",
    "config/selection/activation.json": "{}\n",
    "scripts/agent-docs/check.py": "# check\n",
}


def git(root: Path, *args: str) -> str:
    return subprocess.run(
        ["git", *args], cwd=root, check=True, capture_output=True, text=True
    ).stdout


def run_plan(root: Path) -> tuple[list[str], str]:
    result = subprocess.run(
        ["bash", "scripts/verify-scope.sh"], cwd=root, capture_output=True, text=True
    )
    assert result.returncode == 0, result.stderr
    lines = result.stdout.splitlines()
    body = lines[1:]  # first line reports the changed-path count
    return [line.strip() for line in body if line.startswith("  ")], result.stderr


class VerifyScopeTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="verify-scope-"))
        (self.tmp / "scripts").mkdir()
        shutil.copy(SCRIPT, self.tmp / "scripts/verify-scope.sh")
        for rel, content in FIXTURE_FILES.items():
            path = self.tmp / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        git(self.tmp, "init", "-q")
        git(self.tmp, "config", "user.email", "test@example.invalid")
        git(self.tmp, "config", "user.name", "test")
        git(self.tmp, "add", "-A")
        git(self.tmp, "commit", "-qm", "init")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def touch(self, rel: str):
        path = self.tmp / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a") as handle:
            handle.write("changed\n")

    def test_no_changes_plans_nothing(self):
        result = subprocess.run(
            ["bash", "scripts/verify-scope.sh"], cwd=self.tmp, capture_output=True, text=True
        )
        self.assertEqual(result.returncode, 0)
        self.assertIn("nothing to verify", result.stdout)

    def test_doc_change_runs_no_rust_tooling(self):
        self.touch("docs/readme.md")
        plan, _ = run_plan(self.tmp)
        self.assertEqual(
            plan, ["git diff --check", "python3 scripts/agent-docs/check.py"]
        )

    def test_module_change_filters_lib_tests_to_that_module(self):
        self.touch("src/risk/a.rs")
        plan, _ = run_plan(self.tmp)
        self.assertEqual(
            plan,
            ["git diff --check", "cargo fmt --all -- --check", "cargo test --lib risk::"],
        )

    def test_ticket_audit_runs_once_before_formatting_and_keeps_rust_checks(self):
        command = "python3 -B -m unittest scripts.tests.test_ticket_paper_pilot"
        self.touch("src/decision/ticket_paper_execution.rs")
        plan, _ = run_plan(self.tmp)
        self.assertIn(command, plan)
        self.assertLess(plan.index(command), plan.index("cargo fmt --all -- --check"))
        self.assertIn("cargo test --lib decision::", plan)
        self.touch("scripts/ticket_paper_pilot.py")
        self.touch("src/database/ticket_paper_intent.rs")
        plan, _ = run_plan(self.tmp)
        self.assertEqual(plan.count(command), 1)
        self.assertIn("cargo test --lib database::", plan)

    def test_pilot_change_alone_runs_the_audit(self):
        self.touch("scripts/ticket_paper_pilot.py")
        plan, _ = run_plan(self.tmp)
        self.assertEqual(plan, [
            "git diff --check", "python3 -B -m unittest scripts.tests.test_ticket_paper_pilot"
        ])

    def test_real_account_import_reconcile_and_ops_run_shared_tests_once(self):
        command = ("python3 -B -m unittest scripts.tests.test_winrate_live "
                   "scripts.tests.test_broker_winrate")
        self.touch("scripts/ticket_ops_check.py")
        self.assertEqual(run_plan(self.tmp)[0], [
            "git diff --check", command, "python3 -B -m unittest scripts.tests.test_ticket_readiness"
        ])
        for name in ("import_broker_fills", "import_broker_snapshot", "broker_ledger_reconcile", "winrate_live"):
            self.touch(f"scripts/{name}.py")
        self.assertEqual(run_plan(self.tmp)[0].count(command), 1)

    def test_input_chain_checks_include_auction_and_transfers(self):
        self.touch("src/bin/monitor/winrate.rs")
        self.touch("scripts/sync_tdx_lday.sh")
        plan, _ = run_plan(self.tmp)
        self.assertIn("bash -n scripts/sync_tdx_lday.sh",plan)
        self.assertEqual(sum("test_auction_selection_review" in cmd for cmd in plan),1)

    def test_indicator_audit_for_script_and_rust_renderers(self):
        command = "python3 -B -m unittest scripts.tests.test_audit_push_tech_caliber"
        self.touch("scripts/audit_push_tech_caliber.py")
        self.assertEqual(run_plan(self.tmp)[0], ["git diff --check", command])
        self.touch("src/monitor/ticket_card.rs")
        plan, _ = run_plan(self.tmp)
        self.assertEqual(plan.count(command), 1)
        self.assertLess(plan.index(command), plan.index("cargo fmt --all -- --check"))
        self.assertIn("cargo test --lib monitor::", plan)

    def test_binary_change_targets_the_binary(self):
        self.touch("src/bin/monitor/main.rs")
        plan, _ = run_plan(self.tmp)
        self.assertIn("cargo test --bin monitor", plan)
        self.assertFalse(any(cmd.startswith("cargo test --lib") for cmd in plan))

    def test_ticket_readiness_and_producer_share_the_same_checks(self):
        command = "python3 -B -m unittest scripts.tests.test_ticket_readiness"
        self.touch("scripts/ticket_acceptance_check.py")
        self.assertIn(command, run_plan(self.tmp)[0])
        self.touch("scripts/ticket_readiness.py")
        self.touch("src/bin/monitor/board_coverage.rs")
        self.assertEqual(run_plan(self.tmp)[0].count(command), 1)

    def test_single_file_binary_uses_cargo_name(self):
        self.touch("src/bin/board_member_build.rs")
        plan, _ = run_plan(self.tmp)
        self.assertIn("cargo test --bin board_member_build", plan)
        self.assertNotIn("cargo test --bin board_member_build.rs", plan)

    def test_integration_test_change_targets_the_test_binary(self):
        self.touch("tests/ranking.rs")
        plan, _ = run_plan(self.tmp)
        self.assertIn("cargo test --test ranking", plan)
        self.assertNotIn("cargo check --lib", plan)

    def test_manifest_change_checks_all_targets(self):
        self.touch("Cargo.toml")
        plan, _ = run_plan(self.tmp)
        self.assertIn("cargo check --locked --all-targets", plan)

    def test_activation_input_change_emits_reissue_note_without_compiling(self):
        self.touch("config/selection/activation.json")
        plan, stderr = run_plan(self.tmp)
        self.assertEqual(plan, ["git diff --check"])
        self.assertIn("selection_activation_prepare", stderr)

    def test_lib_change_checks_the_library(self):
        self.touch("src/lib.rs")
        plan, _ = run_plan(self.tmp)
        self.assertIn("cargo check --lib", plan)


if __name__ == "__main__":
    unittest.main()
