#!/usr/bin/env python3
"""Unit tests for scratch_rig.py helpers and gateway gate logic.

  python3 -m unittest scripts.test_scratch_rig
  # or from scripts/: python3 -m unittest test_scratch_rig
"""
import os
import pathlib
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


if __name__ == "__main__":
    unittest.main()
