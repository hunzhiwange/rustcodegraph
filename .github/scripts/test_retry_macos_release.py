import unittest
from unittest.mock import patch

import retry_macos_release as retry


class RetryTests(unittest.TestCase):
    def setUp(self):
        self.run_info = {"id": 42, "run_attempt": 2, "conclusion": "failure"}
        self.job = {
            "id": 123, "name": retry.MAC_JOB, "runner_id": 0,
            "steps": [], "conclusion": "cancelled",
        }
        self.jobs = [self.job, {"conclusion": "success"}, {"conclusion": "skipped"}]
        self.annotations = [{"message": retry.NOT_ACQUIRED}]
        self.current = self.run_info.copy()

    def execute(self):
        with patch.object(retry, "api", side_effect=[
            {"jobs": self.jobs}, self.annotations, self.current,
        ]) as api, patch.object(retry.subprocess, "run") as post:
            retry.retry(self.run_info, "owner/repo")
            self.assertEqual(api.call_args_list[0].args[0],
                             "repos/owner/repo/actions/runs/42/attempts/2/jobs?per_page=100")
            return post

    def test_retries_only_one_job(self):
        self.execute().assert_called_once_with([
            "gh", "api", "--method", "POST", "repos/owner/repo/actions/jobs/123/rerun",
        ], check=True)

    def test_no_retry_after_assignment_or_for_other_jobs(self):
        for change in ({"runner_id": 8}, {"steps": [{"name": "Build artifacts"}]},
                       {"name": "Test macos-latest"}, {"conclusion": "success"}):
            with self.subTest(change=change), patch.dict(self.job, change):
                self.execute().assert_not_called()

    def test_capacity_warning_alone_is_insufficient(self):
        self.annotations = [{"message": "Due to capacity constraints, jobs may queue."}]
        self.execute().assert_not_called()

    def test_manual_rerun_has_started(self):
        self.current.update(run_attempt=3, conclusion=None)
        self.execute().assert_not_called()

    def test_other_build_failed(self):
        self.jobs.append({"conclusion": "failure"})
        self.execute().assert_not_called()
