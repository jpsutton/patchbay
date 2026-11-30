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


if __name__ == "__main__":
    unittest.main()
