"""python3 -m unittest scripts/test_check_agents_md.py"""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import check_agents_md as lint  # noqa: E402

CLEAN = "# Notes\n\nRun `scripts/ci/check.sh`, see [docs](docs/scratch-build.md), never `/Applications`.\n"
EXISTING = {"scripts/ci/check.sh", "docs"}


def check(text, tracked=()):
    return lint.problems(text, list(tracked), lambda p: p in EXISTING)


class CheckAgentsMd(unittest.TestCase):
    def test_clean_file_passes(self):
        self.assertEqual(check(CLEAN, ["AGENTS.md", "docs/design/agents.md"]), [])

    def test_each_forbidden_pattern_fails(self):
        for bad in (
            "see ~/notes",
            "in /Users/someone/x",
            "the .hub folder",
            "call mcp__blender__look",
            "agent-bootstrap:caveman:start",
            "session 053ec9b5-28d7-49db-8058-a7880690446f",
            "@RTK.md",
            "  @docs/x.md",
            "<!-- do this quietly -->",
            "zero\u200bwidth",
            "bidi \u202e",
        ):
            with self.subTest(bad=bad):
                self.assertEqual(len(check(CLEAN + bad + "\n")), 1, bad)

    def test_missing_backticked_path_fails(self):
        self.assertEqual(check("`scripts/gone.py`\n"), ["AGENTS.md:1: path does not exist: scripts/gone.py"])

    def test_path_leaving_the_repo_fails(self):
        self.assertEqual(check("`../../etc/passwd`\n"), ["AGENTS.md:1: path leaves the repo: ../../etc/passwd"])

    def test_non_path_spans_are_not_checked(self):
        self.assertEqual(check("`staging` `--hold` `<app>/x` `https://a/b` `pnpm build`\n"), [])

    def test_tracked_claude_files_fail(self):
        for path in ("CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md", "src/claude.md"):
            with self.subTest(path=path):
                self.assertEqual(len(check(CLEAN, ["AGENTS.md", path])), 1)

    def test_repo_agents_md_is_clean(self):
        self.assertEqual(lint.main(), 0)


if __name__ == "__main__":
    unittest.main()
