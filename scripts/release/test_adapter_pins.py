"""python3 -m unittest scripts/release/test_adapter_pins.py"""
import sys
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).parent))
import adapter_pins as ap  # noqa: E402

CLAUDE, CODEX = "@agentclientprotocol/claude-agent-acp", "@agentclientprotocol/codex-acp"


def fail(error):
    def lookup(_package):
        raise error
    return lookup


class AdapterPins(unittest.TestCase):
    def run_main(self, latest, source=None):
        """(exit code, lines) for `latest`, a version per package; `source` stands in for agents.rs."""
        lines = []
        with tempfile.TemporaryDirectory() as tmp:
            if source is None:
                source = (f'pub const CLAUDE_ACP_PACKAGE: &str = "{CLAUDE}@0.119.2";\n'
                          f'pub const CODEX_ACP_PACKAGE: &str = "{CODEX}@2.12.1";\n')
            file = Path(tmp) / ap.AGENTS_RS
            file.parent.mkdir(parents=True)
            file.write_text(source)
            with mock.patch.object(ap, "ROOT", Path(tmp)):
                code = ap.main([], latest if callable(latest) else latest.__getitem__, lines.append)
        return code, lines

    def test_current_and_ahead_pass(self):
        code, lines = self.run_main({CLAUDE: "0.119.2", CODEX: "2.12.0"})
        self.assertEqual(code, 0)
        self.assertEqual(lines[0], f"{CLAUDE}  ok 0.119.2")
        self.assertIn("ahead", lines[1])

    def test_one_behind_is_1_and_names_both_versions(self):
        code, lines = self.run_main({CLAUDE: "0.120.0", CODEX: "2.12.1"})
        self.assertEqual(code, 1)
        self.assertEqual(lines[0], f"{CLAUDE}  BEHIND 0.119.2 -> 0.120.0")

    def test_versions_compare_as_numbers(self):
        status, _, _ = ap.check("X", "pkg@0.9.0", lambda _: "0.10.0")
        self.assertEqual(status, ap.BEHIND)
        status, _, _ = ap.check("X", "pkg@0.10.0", lambda _: "0.9.0")
        self.assertEqual(status, ap.AHEAD)

    def test_a_failed_lookup_is_2_even_when_the_other_is_behind(self):
        def lookup(package):
            if package == CODEX:
                raise urllib.error.URLError("no route to host")
            return "0.120.0"
        code, lines = self.run_main(lookup)
        self.assertEqual(code, 2)
        self.assertEqual(lines[1], f"{CODEX}  UNKNOWN: no route to host")
        self.assertIn("1 of 2 pins checked", lines[-1])
        self.assertIn(f"not checked: {CODEX}", lines[-1])

    def test_answers_that_make_no_sense_are_unknown(self):
        for lookup in (fail(ValueError("npm's answer has no version")), fail(TimeoutError()),
                       lambda _: "3.0.0-beta.1", lambda _: "latest"):
            status, _, line = ap.check("X", "pkg@1.0.0", lookup)
            self.assertEqual(status, ap.UNKNOWN, line)

    def test_npm_latest_refuses_an_answer_without_a_version(self):
        for body in (b"{}", b"[]", b'{"version": 3}', b"<html>", b" " * (ap.MAX_BYTES + 1)):
            answer = mock.MagicMock()
            answer.__enter__.return_value.read.return_value = body
            with mock.patch("urllib.request.urlopen", return_value=answer), self.assertRaises(ValueError):
                ap.npm_latest("pkg")

    def test_a_missing_pin_is_2(self):
        code, lines = self.run_main({CLAUDE: "0.119.2"},
                                    f'pub const CLAUDE_ACP_PACKAGE: &str = "{CLAUDE}@0.119.2";\n')
        self.assertEqual(code, 2)
        self.assertIn("CODEX_ACP_PACKAGE  UNKNOWN: not found", lines[1])

    def test_both_pins_are_found_in_the_real_file(self):
        asked, lines = [], []
        ap.main([], lambda package: asked.append(package) or "0.0.1", lines.append)
        self.assertEqual(asked, [CLAUDE, CODEX])
        self.assertIn("2 of 2 pins checked", lines[-1])


if __name__ == "__main__":
    unittest.main()
