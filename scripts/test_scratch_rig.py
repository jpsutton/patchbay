#!/usr/bin/env python3
"""Unit tests for scratch_rig.py helpers and gateway gate logic.

  python3 -m unittest scripts.test_scratch_rig
  # or from scripts/: python3 -m unittest test_scratch_rig
"""
import os
import pathlib
import shutil
import socket
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import scratch_rig as rig


class ScopeTagTests(unittest.TestCase):
    def test_scope_tag_is_16_hex_chars(self):
        tag = rig.scope_tag("/tmp/patchbay-rig-test-scope")
        self.assertEqual(len(tag), 16)
        self.assertRegex(tag, r"^[0-9a-f]{16}$")

    def test_scope_tag_stable_for_same_path(self):
        p = "/tmp/patchbay-rig-test-scope-stable"
        self.assertEqual(rig.scope_tag(p), rig.scope_tag(p))


class FreePortTests(unittest.TestCase):
    def test_free_port_avoids_forbidden(self):
        port = rig.free_port()
        self.assertNotIn(port, (41890, 4420, 8765))
        self.assertGreater(port, 0)

    def test_free_port_prefers_when_available(self):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.bind(("127.0.0.1", 0))
            prefer = s.getsockname()[1]
        # prefer is free again after the with-block
        got = rig.free_port(prefer)
        self.assertEqual(got, prefer)


class ListenerGateTests(unittest.TestCase):
    def test_loopback_ok(self):
        self.assertEqual(rig.listener_gate_violations(["127.0.0.1:41901", "127.0.0.1:47012"]), [])

    def test_ipv6_loopback_ok(self):
        self.assertEqual(rig.listener_gate_violations(["[::1]:41901"]), [])

    def test_forbidden_mesh_port(self):
        bad = rig.listener_gate_violations(["127.0.0.1:41890"])
        self.assertTrue(any("41890" in x for x in bad))

    def test_non_loopback(self):
        bad = rig.listener_gate_violations(["0.0.0.0:41901"])
        self.assertTrue(any("non-loopback" in x for x in bad))
        bad2 = rig.listener_gate_violations(["192.168.1.10:41901"])
        self.assertTrue(any("non-loopback" in x for x in bad2))

    def test_is_loopback_helpers(self):
        self.assertTrue(rig.is_loopback_listen("127.0.0.1:9"))
        self.assertTrue(rig.is_loopback_listen("[::1]:9"))
        self.assertFalse(rig.is_loopback_listen("0.0.0.0:9"))
        self.assertFalse(rig.is_loopback_listen("10.0.0.1:9"))


class KeychainCleanupTests(unittest.TestCase):
    def test_delete_scoped_filters_by_suffix(self):
        with mock.patch.object(rig, "keychain_accounts", return_value=[
            "mesh:passphrase",
            "mesh:passphrase#aabbccddeeff0011",
            "prov-1#aabbccddeeff0011",
            "other#deadbeefdeadbeef",
        ]), mock.patch("subprocess.run") as run:
            run.return_value = mock.Mock(returncode=0)
            deleted = rig.delete_scoped_keychain("aabbccddeeff0011")
        self.assertEqual(len(deleted), 2)
        self.assertEqual(run.call_count, 2)
        accounts = []
        for c in run.call_args_list:
            argv = list(c.args[0]) if c.args and isinstance(c.args[0], (list, tuple)) else list(c.args)
            accounts.append(argv[argv.index("-a") + 1])
        self.assertIn("mesh:passphrase#aabbccddeeff0011", accounts)
        self.assertIn("prov-1#aabbccddeeff0011", accounts)
        self.assertNotIn("mesh:passphrase", accounts)


class UiStubTests(unittest.TestCase):
    def test_ensure_ui_dir_writes_index(self):
        with tempfile.TemporaryDirectory() as d:
            ui = rig.ensure_ui_dir(pathlib.Path(d) / "ui")
            self.assertTrue((ui / "index.html").is_file())


class DataDirSafetyTests(unittest.TestCase):
    def test_refuses_live_folder(self):
        with self.assertRaises(ValueError):
            rig.assert_data_dir_safe(str(rig.LIVE))

    def test_refuses_tilde_live_path(self):
        with self.assertRaises(ValueError):
            rig.assert_data_dir_safe("~/Library/Application Support/dev.patchbay.app")

    def test_refuses_ancestor_of_live(self):
        with self.assertRaises(ValueError):
            rig.assert_data_dir_safe(str(rig.LIB / "Application Support"))

    def test_allows_tmp(self):
        with tempfile.TemporaryDirectory() as d:
            got = rig.assert_data_dir_safe(d)
            self.assertTrue(got.is_absolute())


class WritePrivateTests(unittest.TestCase):
    def test_mode_0600_from_creation(self):
        with tempfile.TemporaryDirectory() as d:
            p = pathlib.Path(d) / "secret"
            rig.write_private(p, "x\n")
            self.assertEqual(p.stat().st_mode & 0o777, 0o600)
            self.assertEqual(p.read_text(), "x\n")

    def test_replaces_permissive_existing(self):
        with tempfile.TemporaryDirectory() as d:
            p = pathlib.Path(d) / "secret"
            p.write_text("old\n")
            os.chmod(p, 0o644)
            rig.write_private(p, "new\n")
            self.assertEqual(p.read_text(), "new\n")
            self.assertEqual(p.stat().st_mode & 0o777, 0o600)


class LoopbackWsTests(unittest.TestCase):
    def test_accepts_loopback(self):
        self.assertEqual(rig.require_loopback_ws("ws://127.0.0.1:9/ws"), "ws://127.0.0.1:9/ws")

    def test_rejects_lan(self):
        with self.assertRaises(ValueError):
            rig.require_loopback_ws("ws://192.168.1.1:9/ws")


class ArgParseTests(unittest.TestCase):
    def test_gateway_subcommand_exists(self):
        # Smoke: module exposes gateway helpers used by CLI.
        self.assertTrue(callable(rig.gateway))
        self.assertTrue(callable(rig.gateway_approve))
        self.assertTrue(callable(rig.listener_gate_violations))


class GatewayFinalVerdictTests(unittest.TestCase):
    def test_pass_only_on_clean_success(self):
        self.assertEqual(
            rig.gateway_final_verdict(ok=True, gate_failed=False, interrupted=False),
            "PASS",
        )

    def test_interrupted_never_pass_even_when_ok(self):
        # SIGINT/SIGTERM during --hold after a healthy start must not say PASS.
        self.assertEqual(
            rig.gateway_final_verdict(ok=True, gate_failed=False, interrupted=True),
            "INTERRUPTED",
        )
        self.assertEqual(
            rig.gateway_final_verdict(ok=False, gate_failed=False, interrupted=True),
            "INTERRUPTED",
        )
        self.assertEqual(
            rig.gateway_final_verdict(ok=False, gate_failed=True, interrupted=True),
            "INTERRUPTED",
        )

    def test_fail_and_gate_fail(self):
        self.assertEqual(
            rig.gateway_final_verdict(ok=False, gate_failed=False, interrupted=False),
            "FAIL",
        )
        self.assertEqual(
            rig.gateway_final_verdict(ok=False, gate_failed=True, interrupted=False),
            "GATE_FAIL",
        )
        self.assertEqual(
            rig.gateway_final_verdict(ok=True, gate_failed=True, interrupted=False),
            "GATE_FAIL",
        )


PLANTED = {
    "GH_TOKEN": "gh", "AWS_SECRET_ACCESS_KEY": "aws", "OPENAI_API_KEY": "oa", "BRAVE_API_KEY": "br",
    "SSH_AUTH_SOCK": "/tmp/agent.sock", "NODE_OPTIONS": "--require x", "CLAUDE_CODE_OAUTH_TOKEN": "t",
    "ANTHROPIC_API_KEY": "k", "PATCHBAY_MESSAGE_TOKEN": "m",
}


def assert_scrubbed(test, env):
    for k in PLANTED:
        test.assertNotIn(k, env)
    test.assertEqual(env["CLAUDE_CONFIG_DIR"], str(rig.SCRATCH_CLAUDE))


def tmpdir(test):
    path = pathlib.Path(tempfile.mkdtemp())
    test.addCleanup(shutil.rmtree, path, ignore_errors=True)
    return path


class SignalRestore(unittest.TestCase):
    """run() and gateway() install signal handlers; put the test runner's back."""

    def setUp(self):
        saved = {s: rig.signal.getsignal(s) for s in (rig.signal.SIGINT, rig.signal.SIGTERM, rig.signal.SIGHUP)}
        self.addCleanup(lambda: [rig.signal.signal(s, h) for s, h in saved.items()])


class ScratchEnvTests(unittest.TestCase):
    def test_claude_service_matches_rust_vector(self):
        # Same vector as claude_auth::tests::keychain_service_matches_claude_code.
        self.assertEqual(rig.claude_service("/Users/dfrazer/.claudetvg"), "Claude Code-credentials-986364fc")

    def test_allowlist_drops_everything_else(self):
        live = {"HOME": "/Users/u", "PATH": "/usr/bin", "USER": "u", "LANG": "en_US.UTF-8", "LC_ALL": "C",
                "CLAUDE_CONFIG_DIR": "/Users/u/.claudetvg", **PLANTED}
        env = rig.scratch_env(live)
        self.assertEqual(env, {"HOME": "/Users/u", "PATH": "/usr/bin", "USER": "u", "LANG": "en_US.UTF-8",
                               "LC_ALL": "C", "CLAUDE_CONFIG_DIR": str(rig.SCRATCH_CLAUDE)})
        self.assertEqual(live["CLAUDE_CONFIG_DIR"], "/Users/u/.claudetvg", "caller's env must not be mutated")


class SayTests(unittest.TestCase):
    def test_broken_pipe_falls_back_to_log(self):
        class Gone:
            def write(self, _):
                raise BrokenPipeError

            def flush(self):
                raise BrokenPipeError

        out, err = sys.stdout, sys.stderr
        log = tmpdir(self) / "rig.log"
        try:
            sys.stdout = Gone()
            rig.say("still here", log)
        finally:
            if sys.stdout is not out and hasattr(sys.stdout, "close"):
                sys.stdout.close()
            sys.stdout, sys.stderr = out, err
        self.assertIn("still here", log.read_text())


class RunTests(SignalRestore):
    def run_rig(self, hold=False, wait=None, open_paths=None, table=None, kill=None, tables=None):
        tmp = tmpdir(self)
        scratch = tmp / "scratch"
        proc = mock.Mock(pid=4242)
        proc.wait.side_effect = wait
        logs = []
        real_mkstemp = tempfile.mkstemp

        def mkstemp(**kw):
            fd, path = real_mkstemp(dir=tmp, **kw)
            logs.append(pathlib.Path(path))
            return fd, path

        def popen(*a, **kw):
            scratch.mkdir()
            (scratch / "patchbay.sqlite").touch()
            return proc

        snap = {"live_dir_exists": True, "live_files": {}, "keychain_unscoped": [], "keychain_scoped": []}
        with mock.patch.object(rig, "SCRATCH", scratch), \
             mock.patch.object(rig, "snapshot", return_value=snap), \
             mock.patch.object(rig, "scratch_claude_login", return_value=True), \
             mock.patch.object(rig, "open_paths", **(open_paths or {"return_value": []})), \
             mock.patch.object(rig, "listeners", return_value=[]), \
             mock.patch.object(rig, "scratch_leftovers", return_value=[]), \
             mock.patch.object(rig, "lsregistered", return_value=0), \
             mock.patch.object(rig, "sh"), \
             mock.patch.object(rig.time, "sleep"), \
             mock.patch.object(rig.tempfile, "mkstemp", side_effect=mkstemp), \
             mock.patch.object(rig.subprocess, "Popen", side_effect=popen) as Popen, \
             mock.patch.object(rig.subprocess, "run"), \
             mock.patch.object(rig.os, "killpg") as killpg, \
             mock.patch.object(rig, "ps_table", **({"side_effect": tables} if tables else {"return_value": table or {}})), \
             mock.patch.object(rig.os, "kill", side_effect=kill) as self.kill, \
             mock.patch.dict(os.environ, PLANTED):
            rc = rig.run(str(tmp / "Patchbay Scratch.app"), 0, hold)
        return rc, Popen, killpg, logs

    def test_launches_with_scrubbed_env_in_own_group(self):
        rc, Popen, killpg, logs = self.run_rig()
        self.assertEqual(rc, 0)
        kw = Popen.call_args.kwargs
        assert_scrubbed(self, kw["env"])
        self.assertTrue(kw["start_new_session"])
        killpg.assert_any_call(4242, rig.signal.SIGTERM)

    def test_log_is_private_and_deleted(self):
        _, _, _, logs = self.run_rig()
        self.assertEqual(len(logs), 1)
        self.assertFalse(logs[0].exists(), "teardown must delete the log")

    def test_hold_interrupt_kills_group(self):
        rc, _, killpg, _ = self.run_rig(hold=True, wait=[KeyboardInterrupt, 0, 0])
        self.assertEqual(rc, 0)
        killpg.assert_any_call(4242, rig.signal.SIGTERM)

    def test_interrupt_before_gates_kills_group_and_fails(self):
        rc, _, killpg, logs = self.run_rig(open_paths={"side_effect": KeyboardInterrupt})
        self.assertEqual(rc, 1)
        killpg.assert_any_call(4242, rig.signal.SIGTERM)
        self.assertFalse(logs[0].exists())

    def test_sigterm_and_sighup_map_to_interrupt_during_launch(self):
        seen = {}

        def record(*a, **kw):
            seen.update({s: rig.signal.getsignal(s) for s in (rig.signal.SIGTERM, rig.signal.SIGHUP)})
            return []

        self.run_rig(open_paths={"side_effect": record})
        self.assertEqual(seen, {rig.signal.SIGTERM: rig.interrupt, rig.signal.SIGHUP: rig.interrupt})
        with self.assertRaises(KeyboardInterrupt):
            rig.interrupt(rig.signal.SIGHUP, None)


    def test_descendants_in_other_groups_are_swept(self):
        def kill(pid, sig):
            if sig == 0:
                raise ProcessLookupError  # gone after the sweep

        rc, _, _, _ = self.run_rig(table={5001: 4242, 5002: 5001, 9: 1}, kill=kill)
        self.assertEqual(rc, 0)
        self.kill.assert_any_call(5001, rig.signal.SIGTERM)
        self.kill.assert_any_call(5002, rig.signal.SIGTERM)

    def test_surviving_descendant_fails_the_rig(self):
        rc, _, _, _ = self.run_rig(table={5001: 4242}, kill=lambda pid, sig: None)
        self.assertEqual(rc, 1)
        self.kill.assert_any_call(5001, rig.signal.SIGKILL)


    def test_children_seen_during_hold_are_swept_after_the_app_exits(self):
        def kill(pid, sig):
            if sig == 0:
                raise ProcessLookupError

        # Seen on the first hold poll; the app then exits and they are no longer its children.
        rc, _, _, _ = self.run_rig(hold=True, wait=[rig.subprocess.TimeoutExpired("app", 2), 0, 0, 0],
                                   tables=[{6001: 4242}, {6001: 1}, {6001: 1}], kill=kill)
        self.assertEqual(rc, 0)
        self.kill.assert_any_call(6001, rig.signal.SIGTERM)

    def test_exited_pid_is_never_signalled(self):
        # 6001 was the app's child on the first poll, then exited; its pid may be reused later.
        rc, _, _, _ = self.run_rig(hold=True, wait=[rig.subprocess.TimeoutExpired("app", 2), 0, 0, 0],
                                   tables=[{6001: 4242}, {}, {}])
        self.assertEqual(rc, 0)
        self.assertNotIn(6001, [c.args[0] for c in self.kill.call_args_list])

    def test_ps_failure_during_hold_fails(self):
        rc, _, _, _ = self.run_rig(hold=True, wait=[rig.subprocess.TimeoutExpired("app", 2), 0, 0, 0],
                                   tables=[None, {}, {}])
        self.assertEqual(rc, 1)

    def test_ps_failure_still_stops_the_app_and_fails(self):
        rc, _, killpg, _ = self.run_rig(tables=[None])
        self.assertEqual(rc, 1)
        killpg.assert_any_call(4242, rig.signal.SIGTERM)


class DescendantsTests(unittest.TestCase):
    def test_walks_the_whole_tree_only(self):
        ps = "  1     0\n 100     1\n 101   100\n 102   101\n 200     1\n 103   100\n"
        with mock.patch.object(rig, "sh_checked", return_value=ps + "garbage line here\n"):
            self.assertEqual(sorted(rig.descendants(100, rig.ps_table())), [101, 102, 103])

    def test_ps_failure_is_none_not_empty(self):
        with mock.patch.object(rig, "sh_checked", side_effect=RuntimeError("ps exited 1")):
            self.assertIsNone(rig.ps_table())
        with mock.patch.object(rig, "sh_checked", side_effect=FileNotFoundError("ps")):
            self.assertIsNone(rig.ps_table())

    def test_sweep_skips_gone_pids(self):
        with mock.patch.object(rig.os, "kill", side_effect=ProcessLookupError), mock.patch.object(rig.time, "sleep") as sleep:
            self.assertEqual(rig.sweep([7, 8]), [])
        sleep.assert_not_called()


class GatewayEnvTests(SignalRestore):
    def test_gateway_processes_get_scratch_env(self):
        tmp = tmpdir(self)
        binary = tmp / "patchbayd"
        binary.touch()
        (tmp / "project" / ".git").mkdir(parents=True)
        args = mock.Mock(bin=str(binary), data_dir=str(tmp / "data"), force_mesh_listen=None, web_port=None,
                         mesh_port=None, mock_port=None, ui_dir=None, project=str(tmp / "project"),
                         keep_data=True, name="rig", settle=0)  # tmpdir cleanup removes it; rm -rf would hit the Popen mock
        with mock.patch.object(rig.subprocess, "Popen") as Popen, \
             mock.patch.object(rig, "wait_port", side_effect=[True, False]), \
             mock.patch.object(rig, "stop_proc"), \
             mock.patch.object(rig, "keychain_accounts", return_value=[]), \
             mock.patch.dict(os.environ, PLANTED):
            rc = rig.gateway(args)
        self.assertEqual(rc, 1)  # stops at the daemon's port wait, after the mock and daemon launches
        self.assertEqual(Popen.call_count, 2)
        for c in Popen.call_args_list:
            assert_scrubbed(self, c.kwargs["env"])

    def test_ws_cmd_defaults_to_scratch_env(self):
        with mock.patch.object(rig.subprocess, "run") as run, mock.patch.dict(os.environ, PLANTED):
            run.return_value = mock.Mock(returncode=0, stdout="", stderr="")
            rig.ws_cmd("pending")
        assert_scrubbed(self, run.call_args.kwargs["env"])


if __name__ == "__main__":
    unittest.main()
