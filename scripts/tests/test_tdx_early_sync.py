"""Exercise the early guard without reading a VM or writing the stock database."""

import os
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory
import unittest


class EarlySyncTests(unittest.TestCase):
    def test_deploy_installs_matching_scripts_and_keeps_previous_versions(self):
        scripts = Path(__file__).resolve().parents[1]
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, runtime = root / "repo", root / "runtime"
            (repo / "target/release").mkdir(parents=True)
            (repo / "target/release/monitor").write_text(str(runtime))
            (repo / "scripts").mkdir()
            (runtime / "scripts").mkdir(parents=True)
            names = ("tdx_put_server.py", "sync_tdx_lday.sh")
            for name in names:
                shutil.copyfile(scripts / name, repo / "scripts" / name)
                (runtime / "scripts" / name).write_text("previous")

            # No process discovery or monitor launch in this fixture.
            for name, body in [
                ("pgrep", "exit 1"),
                ("python3", 'if [ "$2" = "$STOCK_ANALYSIS_RUNTIME_ROOT/target/release/monitor" ]; then exit 73; fi\nexec /usr/bin/python3 "$@"'),
            ]:
                cmd = root / name
                cmd.write_text("#!/bin/sh\n" + body + "\n")
                cmd.chmod(0o700)
            result = subprocess.run(
                ["bash", str(scripts / "deploy_monitor_manual.sh"), "--no-build"],
                env=dict(os.environ, PATH=f"{root}:/usr/bin:/bin", STOCK_ANALYSIS_REPO_ROOT=str(repo),
                         STOCK_ANALYSIS_RUNTIME_ROOT=str(runtime)),
                capture_output=True,
                timeout=15,
            )
            self.assertEqual(result.returncode, 73, result.stderr)
            for name in names:
                self.assertEqual((runtime / "scripts" / name).read_bytes(), (scripts / name).read_bytes())
                backups = list((runtime / "scripts").glob(f"{name}.pre-deploy-*"))
                self.assertEqual([p.read_text() for p in backups], ["previous"])

    def test_preflight_requires_both_markets_and_only_precedes_early_transfers(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            script = root / "scripts/sync_tdx_lday.sh"
            script.parent.mkdir()
            shutil.copyfile(Path(__file__).resolve().parents[1] / script.name, script)
            db = root / "empty.sqlite"
            db.touch()
            for file, body in [
                ("target/release/tdx_day_import", "exit 99"),
                ("prlctl", 'printf "%b" "$DATES"'),
                ("ifconfig", "touch network-check-started"),
            ]:
                cmd = root / file
                cmd.parent.mkdir(parents=True, exist_ok=True)
                cmd.write_text("#!/bin/sh\n" + body + "\n")
                cmd.chmod(0o700)
            for early, dates, expected in [
                (True, "20261221\r\n20261221\r\n", 20),
                (True, "20261222\r\n20261221\r\n", 20),
                (True, "20261222\r\n20261222\r\n", 21),
                (False, "20261221\r\n20261221\r\n", 21),
            ]:
                marker = root / "network-check-started"
                marker.unlink(missing_ok=True)
                result = subprocess.run(
                    ["bash", str(script)] + (["--early"] if early else []),
                    env=dict(os.environ, PATH=f"{root}:/usr/bin:/bin", HOME=tmp,
                             STOCK_DB=str(db), SYNC_TARGET_DATE="2026-12-22", DATES=dates),
                    capture_output=True,
                    timeout=10,
                )
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertEqual(marker.exists(), expected == 21)
                self.assertFalse((root / "tdx_lday").exists())


class TransferTests(unittest.TestCase):
    def test_reject_corrupt_wrong_market_truncated_unsafe_and_bad_crc(self):
        import io
        import zipfile
        from scripts import tdx_put_server as upload
        with TemporaryDirectory() as root:
            target = Path(root) / "tdx_sh.zip"
            buf = io.BytesIO()
            for name in ["lday/sh600519.day", "lday/sz000001.day", "../escape.day"]:
                buf.seek(0)
                buf.truncate()
                with zipfile.ZipFile(buf, "w") as z:
                    z.writestr(name, b"A"*32)
                raw = buf.getvalue()
                if name.startswith("lday/sh"):
                    upload.receive(target, io.BytesIO(raw), len(raw))
                    valid = raw
                    raw = raw.replace(b"A"*32, b"B"*32)
                for bad in [raw, raw[:-10], b""]:
                    with self.assertRaises(ValueError):
                        upload.receive(target, io.BytesIO(bad), len(raw))
                self.assertEqual(target.read_bytes(), valid)
                self.assertEqual(list(Path(root).iterdir()), [target])

    def test_retry_each_market_once_without_importing_an_incomplete_pair(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / "scripts"
            scripts.mkdir()
            script = scripts / "sync_tdx_lday.sh"
            shutil.copyfile(Path(__file__).resolve().parents[1] / script.name, script)
            # Isolate this test from the VM and network. The previous test covers the PUT body.
            (scripts / "tdx_put_server.py").write_text("import time; time.sleep(30)")
            db = root / "unused.db"
            db.touch()
            for file, body in [
                ("ifconfig", "echo inet 10.211.55.1"),
                ("lsof", "exit 1"),
                ("sqlite3", "echo 900"),
                ("target/release/tdx_day_import", "echo ok >> imported"),
                ("prlctl", """#!/usr/bin/env python3
import os, sys, zipfile, struct
from pathlib import Path
cmd=sys.argv[-1]
assert ' && curl -fsS ' in cmd
market='sh' if '/tdx_sh.zip' in cmd else 'sz'
count=Path(market)
count.write_text((count.read_text() if count.exists() else '')+'x')
if market=='sh' and (count.read_text()=='x' or os.environ['ALWAYS_FAIL']=='1'):
    sys.exit(22)
with zipfile.ZipFile(Path.home()/'tdx_lday/incoming'/f'tdx_{market}.zip','w') as z:
    z.writestr(f'lday/{market}600519.day',struct.pack('<I',20261222)+bytes(28))
"""),
            ]:
                cmd = root / file
                cmd.parent.mkdir(parents=True, exist_ok=True)
                cmd.write_text((body if body.startswith("#!") else "#!/bin/sh\n"+body)+"\n")
                cmd.chmod(0o700)
            for fail in (True, False):
                proc = subprocess.run(["bash", str(script)], env=dict(
                    os.environ, HOME=tmp, PATH=f"{tmp}:/usr/bin:/bin", STOCK_DB=str(db),
                    SYNC_TARGET_DATE="2026-12-22", ALWAYS_FAIL=str(int(fail))),
                    text=True, capture_output=True, timeout=25)
                self.assertEqual(proc.returncode, 21 if fail else 0, proc.stdout+proc.stderr)
                self.assertEqual((root/"sh").read_text(),"xx")
                (root/"sh").unlink()
                self.assertEqual((root/"imported").exists(),not fail)
                self.assertEqual((root/"sz").exists(),not fail)
