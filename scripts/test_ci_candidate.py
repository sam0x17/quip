"""Offline controls for the main push verification step."""

import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_candidate


class CandidateTest(unittest.TestCase):
    def setUp(self):
        repo = {"id": 42}
        self.candidate = {
            "id": 10, "workflow_id": 9, "path": ".github/workflows/checks.yml",
            "event": "push", "head_branch": "work/w2-batch", "head_sha": "a" * 40,
            "repository": repo, "head_repository": repo,
            "status": "completed", "conclusion": "success", "run_attempt": 1,
            "created_at": "2026-12-31T23:10:00Z", "updated_at": "2027-01-01T00:01:00Z",
        }
        self.main = dict(self.candidate, id=11, head_branch="main", status="in_progress",
                         conclusion=None, created_at="2027-01-01T00:04:00Z")
        self.runs = {"total_count": 2, "workflow_runs": [self.main, self.candidate]}
        self.jobs = {"total_count": 2, "jobs": [
            dict(name="Linux x86_64 / " + name, head_sha="a" * 40, run_id=10, run_attempt=1,
                 status="completed", conclusion="success", labels=["ubuntu-24.04"],
                 runner_group_name="GitHub Actions", steps=[dict(name=step, conclusion="success")])
            for name, step in [("Rust stable", "Workspace tests"), ("performance smoke", "Smoke scenarios")]
        ]}

    def verify(self, attempt=1):
        def get(path):
            if path.startswith("repos/owner/quip/actions/workflows/checks.yml/runs?"):
                self.assertIn("event=push&head_sha=" + "a" * 40, path)
                return self.runs
            self.assertEqual(path, f"repos/owner/quip/actions/runs/10/attempts/{attempt}/jobs?per_page=100")
            return self.jobs

        return ci_candidate.verified_run("owner/quip", 42, "a" * 40, 11, get)

    def test_both_job_and_run_orders(self):
        self.assertEqual(self.verify(), (10, 1))
        self.runs["workflow_runs"].reverse()
        self.jobs["jobs"].reverse()
        self.assertEqual(self.verify(), (10, 1))

    def test_rerun_requires_both_jobs_from_the_same_attempt(self):
        self.candidate["run_attempt"] = 2
        self.jobs["jobs"][0]["run_attempt"] = 2
        self.assertIsNone(self.verify(attempt=2))
        self.jobs["jobs"][1]["run_attempt"] = 2
        self.assertEqual(self.verify(attempt=2), (10, 2))

    @patch("sys.stdout", new_callable=io.StringIO)
    def test_step_output_requires_a_verified_attempt(self, _logs):
        with tempfile.TemporaryDirectory() as folder:
            output = Path(folder) / "output"
            summary = Path(folder) / "summary"
            env = {
                "GITHUB_REPOSITORY": "owner/quip",
                "GITHUB_REPOSITORY_ID": "42",
                "GITHUB_SHA": "a" * 40,
                "GITHUB_RUN_ID": "11",
                "GITHUB_SERVER_URL": "https://github.com",
                "GITHUB_OUTPUT": str(output),
                "GITHUB_STEP_SUMMARY": str(summary),
            }
            with patch.dict(os.environ, env), patch.object(ci_candidate, "verified_run") as check:
                check.side_effect = [subprocess.TimeoutExpired("gh", 15), KeyError(), None, (10, 2)]
                for _ in range(3):
                    ci_candidate.main()
                    self.assertFalse(output.exists() or summary.exists())
                ci_candidate.main()
            self.assertEqual(output.read_text(), "verified=true\n")
            self.assertIn("/owner/quip/actions/runs/10/attempts/2", summary.read_text())

    def test_invalid_run_and_attempt_ids(self):
        for key in ("id", "run_attempt"):
            original = self.candidate[key]
            for invalid in (None, "12", 0, -1, True):
                self.candidate[key] = invalid
                self.assertIsNone(self.verify())
            self.candidate[key] = original

    def test_unrelated_or_incomplete_runs(self):
        for record, changes in [
            (self.runs, {"total_count": 3, "workflow_runs": [self.main]}),
            (self.main, {"id": 12, "run_attempt": 2, "head_branch": "other"}),
            (self.candidate, {
                "id": 11, "workflow_id": 1, "path": "another.yml", "event": "pull_request",
                "head_branch": "main", "head_sha": "b" * 40, "repository": {"id": 4},
                "head_repository": {"id": 5}, "status": "queued", "conclusion": "cancelled",
                "created_at": "2026-12-29T23:10:00Z", "updated_at": "2027-01-01T00:05:00Z",
            }),
            (self.jobs, {"total_count": 1, "jobs": self.jobs["jobs"][:1]}),
            (self.jobs["jobs"][0], {
                "name": "Linux x86_64 / performance smoke", "head_sha": "c" * 40,
                "run_id": 11, "run_attempt": 2, "status": "queued", "conclusion": "skipped",
                "labels": ["self-hosted"], "runner_group_name": "custom", "steps": [],
            }),
            (self.jobs["jobs"][1]["steps"][0], {"conclusion": "skipped"}),
        ]:
            for key, value in changes.items():
                with self.subTest(key=key, value=value):
                    old = record[key]
                    record[key] = value
                    try:
                        self.assertIsNone(self.verify())
                    finally:
                        record[key] = old


if __name__ == "__main__":
    unittest.main()
