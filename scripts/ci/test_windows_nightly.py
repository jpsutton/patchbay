"""Offline tests for the nightly CLI, with gh replaced at the subprocess boundary."""

import contextlib
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("windows_nightly.py")
REPO = "example/project"
SHA = "a" * 40
TITLE = "Windows tests fail on staging"
RUN_URL = f"https://github.example/{REPO}/actions/runs/99"
ISSUES = f"repos/{REPO}/issues"
QUERY = (
    f"repos/{REPO}/actions/workflows/windows-nightly.yml/runs"
    f"?branch=staging&head_sha={SHA}&status=success&per_page=100"
)
BODY = f"Commit: `{SHA}`\nRun: {RUN_URL}\nWindows job: `{{}}`\nArtifact: `windows-test-logs` (if uploaded)"
GH_STDERR = "gh: example failure (HTTP 403)"


def run(conclusion="success", sha=SHA, number=98):
    return {"conclusion": conclusion, "head_sha": sha, "id": number}


def issue(number=7, author="github-actions[bot]", title=TITLE, **extra):
    return {"number": number, "user": {"login": author}, "title": title, **extra}


class Nightly(unittest.TestCase):
    def invoke(self, command, responses, **env):
        with tempfile.TemporaryDirectory(dir=SCRIPT.parent) as directory:
            output = Path(directory) / "output"
            variables = {
                "GITHUB_OUTPUT": str(output),
                "GITHUB_REPOSITORY": REPO,
                "GITHUB_EVENT_NAME": "schedule",
                "GITHUB_SERVER_URL": "https://github.example",
                "HEAD_SHA": SHA,
                "RUN_ID": "99",
                "MOVED_RESULT": "success",
                "ALREADY_PASSED": "false",
                "WINDOWS_RESULT": "failure",
                **env,
            }
            calls = []

            def fake_gh(args, *, check, capture_output, text):
                self.assertEqual(args[:2], ["gh", "api"])
                self.assertTrue(check and capture_output and text)
                self.assertLess(len(calls), len(responses), args)
                response = responses[len(calls)]
                calls.append(args[2:])
                if isinstance(response, Exception):
                    raise response
                return subprocess.CompletedProcess(args, 0, json.dumps(response), "")

            with patch.dict(os.environ, variables, clear=True), patch.object(
                sys, "argv", [str(SCRIPT), command]
            ), patch.object(subprocess, "run", side_effect=fake_gh):
                with self.assertRaises(SystemExit) as exit_status:
                    runpy.run_path(str(SCRIPT), run_name="__main__")
            self.assertEqual(len(calls), len(responses))
            contents = output.read_text() if output.exists() else ""
            return exit_status.exception.code, calls, contents

    def check_history(self, responses, expected, **env):
        code, calls, output = self.invoke("moved", responses, **env)
        self.assertEqual(code, 0)
        self.assertEqual(output, f"already-passed={expected}\n")
        self.assertEqual(calls, [["--paginate", "--slurp", QUERY]] if responses else [])

    def test_same_commit_passed_on_later_page(self):
        self.check_history([[
            {"workflow_runs": [run(sha="b" * 40), run(number=99)]},
            {"workflow_runs": [run()]},
        ]], "true")

    def test_failed_or_cancelled_current_commit_and_successful_other_commit_run_tests(self):
        self.check_history([[{"workflow_runs": [
            run("failure"), run("cancelled"), run(sha="b" * 40), run(number=99),
        ]}]], "false")

    def test_failed_history_query_runs_tests(self):
        self.check_history([subprocess.CalledProcessError(1, "gh")], "false")

    def test_unusable_history_response_runs_tests(self):
        self.check_history([[{"unexpected": []}]], "false")

    def test_dispatch_always_runs_without_querying_history(self):
        self.check_history([], "false", GITHUB_EVENT_NAME="workflow_dispatch")

    def check_report(self, responses, writes, expected_code=0, **env):
        code, calls, _ = self.invoke("report", responses, **env)
        self.assertEqual(code, expected_code)
        lookup = ["--paginate", "--slurp", f"{ISSUES}?state=open&per_page=100"]
        self.assertEqual(calls, [lookup, *writes] if responses else [])

    def create(self, result):
        return ["--method", "POST", ISSUES, "-f", f"title={TITLE}", "-f", f"body={BODY.format(result)}"]

    def comment(self, result):
        return ["--method", "POST", f"{ISSUES}/7/comments", "-f", f"body={BODY.format(result)}"]

    def test_red_opens_one_issue_with_only_run_metadata(self):
        self.check_report([[[]], {}], [self.create("failure")])

    def test_red_comments_on_open_bot_issue_on_later_page(self):
        self.check_report([[[], [issue()]], {}], [self.comment("failure")])

    def test_green_comments_then_closes_open_issue(self):
        self.check_report(
            [[[issue()]], {}, {}],
            [self.comment("success"), ["--method", "PATCH", f"{ISSUES}/7", "-f", "state=closed"]],
            WINDOWS_RESULT="success",
        )

    def test_green_with_no_issue_does_nothing(self):
        self.check_report([[[]]], [], WINDOWS_RESULT="success")

    def test_skip_after_confirmed_pass_does_nothing(self):
        self.check_report([], [], WINDOWS_RESULT="skipped", ALREADY_PASSED="true")

    def test_skip_without_confirmed_pass_is_red(self):
        self.check_report([[[]], {}], [self.create("skipped")], 1, WINDOWS_RESULT="skipped")

    def test_skip_after_failed_history_check_is_red_even_with_output(self):
        self.check_report(
            [[[]], {}], [self.create("skipped")], 1,
            WINDOWS_RESULT="skipped", MOVED_RESULT="failure", ALREADY_PASSED="true",
        )

    def test_cancelled_is_red_even_after_confirmed_pass(self):
        self.check_report(
            [[[]], {}], [self.create("cancelled")], 1,
            WINDOWS_RESULT="cancelled", ALREADY_PASSED="true",
        )

    def test_timeout_is_red(self):
        self.check_report([[[]], {}], [self.create("timed_out")], 1, WINDOWS_RESULT="timed_out")

    def test_only_exact_title_from_bot_and_no_pull_requests(self):
        others = [
            issue(author="example-user"),
            issue(title=TITLE + "!"),
            issue(pull_request={}),
        ]
        self.check_report([[others], {}], [self.create("failure")])

    def test_failed_issue_write_exits_nonzero(self):
        self.check_report(
            [[[]], subprocess.CalledProcessError(1, "gh")], [self.create("failure")], 1,
        )

    def test_failed_gh_call_prints_its_stderr_to_the_job_log(self):
        failure = subprocess.CalledProcessError(1, "gh", stderr=GH_STDERR + "\n")
        for name, check, args in (
            ("history query", self.check_history, ([failure], "false")),
            ("issue lookup", self.check_report, ([failure], [], 1)),
            ("issue write", self.check_report, ([[[]], failure], [self.create("failure")], 1)),
        ):
            with self.subTest(name):
                log = io.StringIO()
                with contextlib.redirect_stderr(log):
                    check(*args)
                self.assertIn(GH_STDERR, log.getvalue())

    def test_gh_stderr_stays_out_of_the_issue_text(self):
        failure = subprocess.CalledProcessError(1, "gh", stderr=GH_STDERR + "\n")
        for name, responses in (("issue lookup", [failure]), ("issue write", [[[]], failure])):
            with self.subTest(name):
                _, calls, _ = self.invoke("report", responses)
                self.assertFalse([arg for call in calls for arg in call if GH_STDERR in arg])


if __name__ == "__main__":
    unittest.main()
