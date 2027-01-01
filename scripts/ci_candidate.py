"""Reuse the Linux checks on the exact commit just promoted to main."""

import datetime
import json
import os
import subprocess


def api(path):
    result = subprocess.run(
        ["gh", "api", path], stdout=subprocess.PIPE, check=True, timeout=15
    )
    return json.loads(result.stdout)


def timestamp(value):
    return datetime.datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ")


def verified_run(repo, repo_id, commit, run_id, get=api):
    runs = get(
        f"repos/{repo}/actions/workflows/checks.yml/runs"
        f"?event=push&head_sha={commit}&per_page=100"
    )
    # Expect just this push and one reviewed candidate. An incomplete or
    # ambiguous history costs a fresh run, never a missing check.
    if runs["total_count"] != 2 or len(runs["workflow_runs"]) != 2:
        return None
    first, second = runs["workflow_runs"]
    main, candidate = (first, second) if first["id"] == run_id else (second, first)
    for run in (main, candidate):
        if (
            run["repository"]["id"] != repo_id
            or run["head_repository"]["id"] != repo_id
            or run["event"] != "push"
            or run["head_sha"] != commit
            or run["path"] != ".github/workflows/checks.yml"
            or run["workflow_id"] != main["workflow_id"]
        ):
            return None

    previous = candidate["id"]
    attempt = candidate["run_attempt"]
    if (
        main["id"] != run_id
        or main["head_branch"] != "main"
        or main["run_attempt"] != 1
        or type(previous) is not int or previous <= 0 or previous == run_id
        or type(attempt) is not int or attempt <= 0
        or not candidate["head_branch"].startswith("work/w2-")
        or candidate["status"] != "completed"
        or candidate["conclusion"] != "success"
    ):
        return None
    landed = timestamp(main["created_at"])
    started = timestamp(candidate["created_at"])
    finished = timestamp(candidate["updated_at"])
    if not started <= finished <= landed or landed - started > datetime.timedelta(days=1):
        return None

    # A successful workflow can contain skipped jobs. Check the specific
    # attempt and the test steps, so a reuse can never authorize another reuse.
    jobs = get(f"repos/{repo}/actions/runs/{previous}/attempts/{attempt}/jobs?per_page=100")
    required = {
        "Linux x86_64 / Rust stable": "Workspace tests",
        "Linux x86_64 / performance smoke": "Smoke scenarios",
    }
    if jobs["total_count"] != len(required) or len(jobs["jobs"]) != len(required):
        return None
    for job in jobs["jobs"]:
        step = required.pop(job["name"], None)
        if (
            not step
            or job["run_id"] != previous
            or job["run_attempt"] != attempt
            or job["head_sha"] != commit
            or job["status"] != "completed"
            or job["conclusion"] != "success"
            or job["labels"] != ["ubuntu-24.04"]
            or job["runner_group_name"] != "GitHub Actions"
            or [s["conclusion"] for s in job["steps"] if s["name"] == step] != ["success"]
        ):
            return None
    return previous, attempt


def main():
    repo = os.environ["GITHUB_REPOSITORY"]
    commit = os.environ["GITHUB_SHA"]
    try:
        source = verified_run(
            repo, int(os.environ["GITHUB_REPOSITORY_ID"]), commit, int(os.environ["GITHUB_RUN_ID"])
        )
    except (OSError, subprocess.SubprocessError, KeyError, ValueError, TypeError, AttributeError) as error:
        print(f"Candidate lookup failed ({type(error).__name__}). Running all checks.")
        return
    if source is None:
        print("No verified candidate found. Running all checks.")
        return
    run_id, attempt = source
    url = f"{os.environ['GITHUB_SERVER_URL']}/{repo}/actions/runs/{run_id}/attempts/{attempt}"
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
        print(f"Verified [Linux tests and performance smoke]({url}) for `{commit}`.", file=summary)
    print(f"Reusing {url} for {commit}")
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print("verified=true", file=output)


if __name__ == "__main__":
    main()
