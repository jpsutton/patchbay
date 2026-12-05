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
                mock.patch.object(linux_gate, "run_child", return_value=0), \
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


class BuildLease(unittest.TestCase):
    """The docker run holds one build-lease (pb-20261205-24); a fake lease command stands in for build-lease.sh."""

    FAKE = "#!/bin/sh\n# fake build-lease: log argv, then run the command after --\necho \"$@\" >> \"$FAKE_LEASE_LOG\"\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n"

    def fake_tool(self):
        import os, stat, tempfile
        d = Path(tempfile.mkdtemp())
        tool = d / "build-lease.sh"
        tool.write_text(self.FAKE)
        tool.chmod(tool.stat().st_mode | stat.S_IXUSR)
        return str(tool), str(d / "log")

    def test_tool_present_absent_and_off(self):
        import os, tempfile
        with mock.patch.dict(os.environ, {"PATCHBAY_BUILD_LEASE": "/x/build-lease.sh"}):
            self.assertEqual(linux_gate.lease_tool(), "/x/build-lease.sh")
        with mock.patch.dict(os.environ, {"PATCHBAY_BUILD_LEASE": ""}):
            self.assertIsNone(linux_gate.lease_tool())
        home = Path(tempfile.mkdtemp())
        env = {k: v for k, v in os.environ.items() if k != "PATCHBAY_BUILD_LEASE"}
        with mock.patch.dict(os.environ, env, clear=True), mock.patch.object(Path, "home", return_value=home):
            self.assertIsNone(linux_gate.lease_tool(), "no build-lease.sh in ~/.local/bin")
            (home / ".local/bin").mkdir(parents=True)
            t = home / ".local/bin/build-lease.sh"
            t.write_text("#!/bin/sh\n")
            t.chmod(0o755)
            self.assertEqual(linux_gate.lease_tool(), str(t))

    def test_lease_runs_the_command_with_weight_6_and_a_label(self):
        import os, subprocess, tempfile
        tool, log = self.fake_tool()
        flag = os.path.join(tempfile.mkdtemp(), "granted")
        argv = linux_gate.lease_argv(tool, "/some/dir/pb-20261205-24", flag, ["sh", "-c", "exit 3"])
        with mock.patch.dict(os.environ, {"FAKE_LEASE_LOG": log}):
            rc = subprocess.run(argv).returncode
        self.assertEqual(rc, 3, "the command's own exit code comes back")
        self.assertTrue(os.path.exists(flag), "the command started under the lease")
        logged = Path(log).read_text()
        self.assertIn("run --weight 6 --label patchbay:pb-20261205-24:gate --timeout 1800 --", logged)
        self.assertFalse(linux_gate.lease_timed_out(tool, rc, flag))

    def test_lease_wait_is_bounded_and_configurable(self):
        import os
        with mock.patch.dict(os.environ, {"PATCHBAY_GATE_LEASE_TIMEOUT": "90"}):
            argv = linux_gate.lease_argv("/t", "/wt/x", "/f", ["docker"])
        self.assertEqual(argv[argv.index("--timeout") + 1], "90")

    def test_exit_75_is_a_lease_timeout_only_when_the_command_never_started(self):
        import os, tempfile
        flag = os.path.join(tempfile.mkdtemp(), "granted")
        self.assertTrue(linux_gate.lease_timed_out("/t", 75, flag))
        Path(flag).write_text("")
        self.assertFalse(linux_gate.lease_timed_out("/t", 75, flag), "the container itself exited 75")
        os.remove(flag)
        self.assertFalse(linux_gate.lease_timed_out("/t", 1, flag))
        self.assertFalse(linux_gate.lease_timed_out(None, 75, flag), "unleased: 75 is the container's")

    def run_main(self, tool_env, docker_rc, grant, raises=False):
        """main() with docker mocked: returns (exit code, stdout, stderr, argv of the docker step)."""
        import io, os, subprocess, tempfile
        from contextlib import redirect_stdout, redirect_stderr
        d = Path(tempfile.mkdtemp())
        (d / "scripts/ci").mkdir(parents=True)
        (d / "scripts/ci/deps-ubuntu.sh").write_text("packages=(\n  a\n)\n")
        seen = []

        def fake_child(argv, env, input_text):
            argv = list(argv)
            seen.append(argv)
            if grant and "-c" in argv:  # the lease wrapper: record that the command started
                open(argv[argv.index("-c") + 2], "w").close()
            if raises:
                raise RuntimeError("launch failed")
            return docker_rc

        out, err = io.StringIO(), io.StringIO()
        env = {"PATCHBAY_GATE_LOCK_DIR": tempfile.mkdtemp(), "CARGO_SLOT_ROOT": tempfile.mkdtemp(), "PATCHBAY_BUILD_LEASE": tool_env}
        with mock.patch.object(sys, "argv", ["x", "--repo", str(d), "--cmd", "true"]), \
                mock.patch.dict(os.environ, env), \
                mock.patch.object(linux_gate, "ensure_docker", return_value={}), \
                mock.patch.object(linux_gate.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, stdout="", stderr="")), \
                mock.patch.object(linux_gate, "run_child", side_effect=fake_child), \
                mock.patch.object(linux_gate, "sweep_and_trim"), \
                redirect_stdout(out), redirect_stderr(err):
            code = linux_gate.main()
        return code, out.getvalue(), err.getvalue(), seen[0] if seen else None

    def test_gate_takes_the_lease_around_the_docker_run(self):
        code, out, err, argv = self.run_main("/fake/build-lease.sh", 0, grant=True)
        self.assertEqual(code, 0)
        self.assertEqual(argv[:6], ["/fake/build-lease.sh", "run", "--weight", "6", "--label", argv[5]])
        self.assertTrue(argv[5].startswith("patchbay:") and argv[5].endswith(":gate"))
        self.assertIn("docker", argv)
        self.assertTrue(out.splitlines()[-1].startswith("linux: PASS"), out)
        self.assertNotIn("unleased", err)
        self.assertIn("linux: taking a build-lease (weight 6, waits up to 1800s", out)

    def test_gate_without_build_lease_says_so_and_runs_unleased(self):
        code, out, err, argv = self.run_main("", 0, grant=False)
        self.assertEqual(code, 0)
        self.assertEqual(argv[:2], ["docker", "run"], "no lease prefix")
        self.assertIn("build-lease.sh not found", err)
        self.assertTrue(out.splitlines()[-1].startswith("linux: PASS"), out)

    def test_gate_fails_loudly_when_the_lease_times_out(self):
        code, out, err, argv = self.run_main("/fake/build-lease.sh", 75, grant=False)
        self.assertEqual(code, 1)
        self.assertIn("build-lease timed out", err)
        last = out.splitlines()[-1]
        self.assertTrue(last.startswith("linux: FAIL (build-lease timed out; nothing ran)"), last)

    def test_a_container_exit_75_is_a_normal_fail_not_a_lease_timeout(self):
        code, out, err, _ = self.run_main("/fake/build-lease.sh", 75, grant=True)
        self.assertEqual(code, 1)
        self.assertNotIn("timed out", err + out)
        self.assertTrue(out.splitlines()[-1].startswith("linux: FAIL"), out)

    def test_a_launch_error_leaves_no_lease_temp_dir(self):
        import tempfile
        tmp = tempfile.mkdtemp()
        with mock.patch.object(tempfile, "tempdir", tmp):
            with self.assertRaises(RuntimeError):
                self.run_main("/fake/build-lease.sh", 0, grant=False, raises=True)
        self.assertEqual([p for p in Path(tmp).iterdir() if p.name.startswith("gate-lease-")], [])

    def test_a_normal_run_leaves_no_lease_temp_dir(self):
        import tempfile
        tmp = tempfile.mkdtemp()
        with mock.patch.object(tempfile, "tempdir", tmp):
            self.run_main("/fake/build-lease.sh", 0, grant=True)
        self.assertEqual([p for p in Path(tmp).iterdir() if p.name.startswith("gate-lease-")], [])

    def test_unleased_run_makes_no_lease_temp_dir(self):
        import tempfile
        tmp = tempfile.mkdtemp()
        with mock.patch.object(tempfile, "tempdir", tmp):
            self.run_main("", 0, grant=False)
        self.assertEqual([p for p in Path(tmp).iterdir() if p.name.startswith("gate-lease-")], [])

    def test_stopping_the_gate_stops_a_lease_that_is_still_waiting(self):
        """SIGTERM while build-lease.sh is queued (before it runs the command) must not leave it to start later."""
        import os, subprocess, threading, time
        started = []
        real_popen = subprocess.Popen

        def spy(*a, **kw):
            p = real_popen(*a, **kw)
            started.append(p)
            return p

        # a "lease" that is still waiting: its shell and the sleep it runs both belong to its process group
        done = []
        with mock.patch.object(linux_gate.subprocess, "Popen", side_effect=spy):
            t = threading.Thread(target=lambda: done.append(linux_gate.run_child(["sh", "-c", "sleep 60 & wait"], None, "")))
            t.start()
            for _ in range(50):
                if started:
                    break
                time.sleep(0.1)
            time.sleep(0.3)
            self.assertTrue(t.is_alive(), "still waiting")
            linux_gate.kill_children()
            t.join(15)
        self.assertFalse(t.is_alive(), "run_child returned once the child was stopped")
        self.assertIsNotNone(started[0].poll())
        with self.assertRaises(ProcessLookupError):
            os.killpg(started[0].pid, 0)  # nothing of the group is left
        self.assertEqual(linux_gate._CHILDREN, [])

    def test_every_stop_signal_removes_the_container_and_the_lease(self):
        """SIGTERM, SIGHUP and SIGINT all run kill_container: stop the lease/child group, docker rm -f, exit."""
        import signal
        handlers = {}
        ok = __import__("subprocess").CompletedProcess([], 0, stdout="", stderr="")
        calls = []

        def capture(sig, fn):
            handlers[sig] = fn

        def fake_run(argv, *a, **kw):
            calls.append(list(argv))
            return ok

        import io, os, tempfile
        from contextlib import redirect_stdout, redirect_stderr
        d = Path(tempfile.mkdtemp())
        (d / "scripts/ci").mkdir(parents=True)
        (d / "scripts/ci/deps-ubuntu.sh").write_text("packages=(\n  a\n)\n")
        with mock.patch.object(sys, "argv", ["x", "--repo", str(d), "--cmd", "true"]), \
                mock.patch.dict(os.environ, {"PATCHBAY_GATE_LOCK_DIR": tempfile.mkdtemp(), "CARGO_SLOT_ROOT": tempfile.mkdtemp(), "PATCHBAY_BUILD_LEASE": "/fake/build-lease.sh"}), \
                mock.patch.object(linux_gate, "ensure_docker", return_value={}), \
                mock.patch.object(linux_gate.subprocess, "run", side_effect=fake_run), \
                mock.patch.object(linux_gate, "run_child", return_value=0), \
                mock.patch.object(linux_gate, "sweep_and_trim"), \
                mock.patch.object(linux_gate.signal, "signal", side_effect=capture), \
                redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            linux_gate.main()
        self.assertEqual(set(handlers), {signal.SIGTERM, signal.SIGHUP, signal.SIGINT})
        for sig, fn in handlers.items():
            calls.clear()
            with mock.patch.object(linux_gate, "kill_children") as kc, mock.patch.object(linux_gate.os, "_exit") as ex, \
                    mock.patch.object(linux_gate.subprocess, "run", side_effect=fake_run):
                fn(sig, None)
            kc.assert_called_once()
            ex.assert_called_once_with(143)
            self.assertTrue(any(c[:3] == ["docker", "rm", "-f"] for c in calls), f"docker rm -f on {sig}")

    def test_sigterm_while_waiting_on_the_child_stops_it_and_exits(self):
        """The real signal path: SIGTERM arrives while the main thread sits in Popen.wait() (a lease still queued).
        It once deadlocked on Popen's own wait lock, leaving the gate and its lock stuck."""
        import os, subprocess, tempfile, time
        pidfile = os.path.join(tempfile.mkdtemp(), "child.pid")
        code = (
            "import os, signal, sys, threading\n"
            "sys.path.insert(0, %r)\n"
            "import linux_gate\n"
            "def h(*_):\n"
            "    linux_gate.kill_children(in_handler=True)\n"
            "    os._exit(143)\n"
            "signal.signal(signal.SIGTERM, h)\n"
            "threading.Timer(1, lambda: os.kill(os.getpid(), signal.SIGTERM)).start()\n"
            "linux_gate.run_child(['sh', '-c', 'echo $$ > %s; sleep 60 & wait'], None, 'x')\n"
        ) % (str(Path(__file__).resolve().parent), pidfile)
        t0 = time.time()
        r = subprocess.run([sys.executable, "-c", code], timeout=30)
        self.assertEqual(r.returncode, 143)
        self.assertLess(time.time() - t0, 25)
        child = int(Path(pidfile).read_text())
        with self.assertRaises(ProcessLookupError):
            os.killpg(child, 0)  # the queued child's whole group is gone


if __name__ == "__main__":
    unittest.main()
