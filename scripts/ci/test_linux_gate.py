import sys
import unittest
from unittest import mock
from pathlib import Path

import linux_gate

ROOT = Path(__file__).resolve().parents[2]

SAMPLE = """\
jobs:
  other:
    steps:
      - run: cargo test --not-this-one
  linux:
    steps:
      - uses: actions/checkout@v4
      - name: Unit tests
        working-directory: src-tauri
        run: cargo test --lib --locked
      - name: Multi
        run: |
          set -e
          cargo test --test x --locked
          grep -q ok log
  windows:
    steps:
      - run: cargo test --windows-only
"""


class LinuxGate(unittest.TestCase):
    def test_sample(self):
        self.assertEqual(linux_gate.linux_steps(SAMPLE), [
            ("src-tauri", "cargo test --lib --locked"),
            (".", "set -e\ncargo test --test x --locked\ngrep -q ok log"),
        ])

    def test_empty_when_nothing_parsed(self):
        self.assertEqual(linux_gate.linux_steps(""), [])
        self.assertEqual(linux_gate.linux_steps("jobs:\n  linux:\n    steps:\n      - run: echo hi\n"), [])

    def test_empty_list_fails(self):
        d = Path(__import__("tempfile").mkdtemp())
        (d / ".github/workflows").mkdir(parents=True)
        (d / ".github/workflows/checks.yml").write_text("jobs:\n")
        (d / "scripts/ci").mkdir(parents=True)
        (d / "scripts/ci/deps-ubuntu.sh").write_text("packages=(\n  a\n)\n")
        with mock.patch.object(sys, 'argv', ['x', '--repo', str(d)]):
            self.assertEqual(linux_gate.main(), 1)

    def test_live_checks_yml(self):
        steps = linux_gate.linux_steps((ROOT / linux_gate.WORKFLOW).read_text())
        self.assertIn(("src-tauri", "cargo test --lib --locked --features ipc-test"), steps)
        self.assertTrue(any("fd_lifecycle_stress" in b for _, b in steps))
        self.assertIn("libwebkit2gtk-4.1-dev", linux_gate.apt_packages((ROOT / linux_gate.DEPS).read_text()))

    def test_tree_label(self):
        self.assertEqual(linux_gate.tree_label("a" * 40, 0), "tree aaaaaaaaaaaa clean")
        self.assertEqual(linux_gate.tree_label("b" * 40, 3), "tree bbbbbbbbbbbb dirty (3 changed)")
        self.assertEqual(linux_gate.tree_label("", 0), "tree unknown clean")
        self.assertEqual(linux_gate.tree_label("c" * 40, 0, "d" * 40), "tree cccccccccccc clean content dddddddddddd")

    def test_tree_digest_sees_an_edit_to_an_already_dirty_file(self):
        import subprocess, tempfile
        d = Path(tempfile.mkdtemp())
        subprocess.run(["git", "init", "-q"], cwd=d, check=True)
        subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"], cwd=d, check=True)
        (d / "f.rs").write_text("one")
        files = linux_gate.tree_files(d)
        first = linux_gate.tree_state(d, files)
        (d / "f.rs").write_text("two")  # same path, same dirty count
        second = linux_gate.tree_state(d, files)
        self.assertEqual(first[:2], second[:2])
        self.assertNotEqual(first[2], second[2])

    def test_target_lock_is_exclusive(self):
        import os, tempfile, threading, time
        with mock.patch.dict(os.environ, {"PATCHBAY_GATE_LOCK_DIR": tempfile.mkdtemp()}):
            first = linux_gate.take_target_lock('/wt')
            got = []
            t = threading.Thread(target=lambda: got.append(linux_gate.take_target_lock('/wt')))
            t.start()
            time.sleep(0.5)
            self.assertEqual(got, [], "a second gate must wait while the first holds the target")
            first.close()
            t.join(5)
            self.assertEqual(len(got), 1)
            got[0].close()

    def test_target_lock_wait_is_bounded_and_names_the_holder(self):
        import os, tempfile
        with mock.patch.dict(os.environ, {"PATCHBAY_GATE_LOCK_DIR": tempfile.mkdtemp(), "PATCHBAY_GATE_LOCK_TIMEOUT": "1"}):
            held = linux_gate.take_target_lock("/the/holder")
            with self.assertRaises(TimeoutError) as c:
                linux_gate.take_target_lock("/waiter")
            self.assertIn("/the/holder", str(c.exception))
            self.assertIn(f"pid {os.getpid()}", str(c.exception))
            held.close()

    def test_path_packages_of_live_tree(self):
        names = linux_gate.path_packages(ROOT, linux_gate.tree_files(ROOT))
        self.assertIn("patchbay", names)
        self.assertNotIn("serde", names)

    def test_sweep_target(self):
        import os, tempfile, time
        root, now, old = Path(tempfile.mkdtemp()), time.time(), time.time() - 30 * 86400

        def unit(rel, t):  # a unit dir whose fingerprint was written and last read at t
            fp = root / "debug" / rel / "fingerprint"
            fp.mkdir(parents=True)
            (fp / "f").write_text("x")
            os.utime(fp / "f", (t, t))
            return fp.parent

        before = now - 3600
        stale_ws, fresh_ws = unit("build/patchbay/old", before - 60), unit("build/patchbay/new", now)
        used_dep, new_dep = unit("build/serde/a", before - 60), unit("build/serde/b", now)
        idle_dep = unit("build/ring/a", old)
        (root / linux_gate.STAMP).touch()
        os.utime(root / linux_gate.STAMP, (before, before))
        inc = root / "debug" / "incremental"
        for name, t in (("patchbay-aaa", before - 60), ("patchbay-bbb", now), ("other-ccc", old), ("kept-ddd", before - 60)):
            (inc / name).mkdir(parents=True)
            os.utime(inc / name, (t, t))
        n, _ = linux_gate.sweep_target(root, {"patchbay"}, now=now)
        gone = lambda p: not p.exists()
        self.assertTrue(gone(stale_ws), "a path crate's units from another graph are never reused")
        self.assertFalse(gone(fresh_ws))
        self.assertFalse(gone(used_dep), "a dependency variant another worktree uses must survive a rebuild of its sibling")
        self.assertFalse(gone(new_dep))
        self.assertTrue(gone(idle_dep), "a dependency unread for SWEEP_KEEP_DAYS goes")
        self.assertEqual(sorted(p.name for p in inc.iterdir()), ["kept-ddd", "patchbay-bbb"])
        self.assertEqual(n, 4)

    def test_a_crashing_sweep_still_prints_the_verdict(self):
        import io, os, subprocess, tempfile
        from contextlib import redirect_stdout
        d = Path(tempfile.mkdtemp())
        (d / "scripts/ci").mkdir(parents=True)
        (d / "scripts/ci/deps-ubuntu.sh").write_text("packages=(\n  a\n)\n")
        ok = subprocess.CompletedProcess([], 0, stdout="", stderr="")
        out = io.StringIO()
        with mock.patch.object(sys, "argv", ["x", "--repo", str(d), "--cmd", "true"]), \
                mock.patch.dict(os.environ, {"PATCHBAY_GATE_LOCK_DIR": tempfile.mkdtemp(), "CARGO_SLOT_ROOT": tempfile.mkdtemp()}), \
                mock.patch.object(linux_gate, "ensure_docker", return_value={}), \
                mock.patch.object(linux_gate.subprocess, "run", return_value=ok), \
                mock.patch.object(linux_gate, "sweep_and_trim", side_effect=FileNotFoundError("colima")), \
                redirect_stdout(out):
            self.assertEqual(linux_gate.main(), 0)
        lines = out.getvalue().splitlines()
        self.assertIn("linux: sweep skipped: colima", lines)
        self.assertTrue(lines[-1].startswith("linux: PASS"), lines[-1])

    def test_sweep_needs_the_run_stamp(self):
        import tempfile
        with self.assertRaises(OSError):
            linux_gate.sweep_target(tempfile.mkdtemp(), set())


if __name__ == "__main__":
    unittest.main()
