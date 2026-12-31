"""Check Windows nightly run history and maintain its staging failure issue."""

import json
import os
import subprocess
import sys


TITLE = "Windows tests fail on staging"
BOT = "github-actions[bot]"


def gh_api(*args):
    try:
        return subprocess.run(
            ["gh", "api", *args], check=True, capture_output=True, text=True
        ).stdout
    except subprocess.CalledProcessError as error:
        # gh's reason goes to the job log, never to the issue text.
        if error.stderr:
            print(error.stderr.strip(), file=sys.stderr)
        raise


def pages(endpoint):
    return json.loads(gh_api("--paginate", "--slurp", endpoint))


def already_passed(repo, sha, run_id):
    if os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch":
        return False
    endpoint = (
        f"repos/{repo}/actions/workflows/windows-nightly.yml/runs"
        f"?branch=staging&head_sha={sha}&status=success&per_page=100"
    )
    try:
        return any(
            str(run["id"]) != run_id and run["head_sha"] == sha and run["conclusion"] == "success"
            for page in pages(endpoint)
            for run in page["workflow_runs"]
        )
    except (OSError, subprocess.CalledProcessError, ValueError, KeyError, TypeError):
        print("Could not check Windows nightly history. Running the tests.", file=sys.stderr)
        return False


def report(repo, sha, run_id):
    result = os.environ["WINDOWS_RESULT"]
    if (
        result == "skipped"
        and os.environ["MOVED_RESULT"] == "success"
        and os.environ["ALREADY_PASSED"] == "true"
    ):
        return 0

    issues = f"repos/{repo}/issues"
    number = next(
        (
            issue["number"]
            for page in pages(f"{issues}?state=open&per_page=100")
            for issue in page
            if issue["title"] == TITLE
            and issue["user"]["login"] == BOT
            and "pull_request" not in issue
        ),
        None,
    )
    server = os.environ["GITHUB_SERVER_URL"]
    body = (
        f"Commit: `{sha}`\n"
        f"Run: {server}/{repo}/actions/runs/{run_id}\n"
        f"Windows job: `{result}`\n"
        "Artifact: `windows-test-logs` (if uploaded)"
    )
    if number is not None:
        gh_api("--method", "POST", f"{issues}/{number}/comments", "-f", f"body={body}")
        if result == "success":
            gh_api("--method", "PATCH", f"{issues}/{number}", "-f", "state=closed")
    elif result != "success":
        gh_api("--method", "POST", issues, "-f", f"title={TITLE}", "-f", f"body={body}")

    # A skipped Windows job does not itself fail the workflow.
    return int(result not in ("success", "failure"))


def main(command):
    repo = os.environ["GITHUB_REPOSITORY"]
    sha = os.environ["HEAD_SHA"]
    run_id = os.environ["RUN_ID"]
    if command == "moved":
        passed = already_passed(repo, sha, run_id)
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            print(f"already-passed={str(passed).lower()}", file=output)
        return 0
    if command == "report":
        try:
            return report(repo, sha, run_id)
        except (OSError, subprocess.CalledProcessError, ValueError, KeyError, TypeError) as error:
            print(f"Could not update the Windows nightly issue: {error}", file=sys.stderr)
            return 1
    sys.exit(f"Unknown Windows nightly command: {command}")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
