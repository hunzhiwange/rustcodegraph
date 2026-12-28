"""Retry an unassigned release job, leaving completed matrix siblings alone."""

import json
import os
from pathlib import Path
import subprocess

MAC_JOB = "build-local-artifacts (aarch64-apple-darwin, x86_64-apple-darwin)"
NOT_ACQUIRED = "The job was not acquired by Runner of type hosted even after multiple attempts"


def api(path):
    return json.loads(subprocess.check_output(["gh", "api", path], text=True))


def retry(run, repo):
    root = f"repos/{repo}"
    url = f"{root}/actions/runs/{run['id']}"
    jobs = api(f"{url}/attempts/{run['run_attempt']}/jobs?per_page=100")["jobs"]
    failed = [j for j in jobs if j["conclusion"] not in ("success", "skipped")]
    if len(failed) != 1:
        return
    job = failed[0]
    if (job["name"] != MAC_JOB or job["conclusion"] not in ("cancelled", "failure")
            or job["runner_id"] or job["steps"]):
        return

    annotations = api(f"{root}/check-runs/{job['id']}/annotations")
    if not any(a["message"].startswith(NOT_ACQUIRED) for a in annotations):
        return

    # A maintainer may already have restarted the job since the event fired.
    current = api(url)
    if current["run_attempt"] != run["run_attempt"] or current["conclusion"] != "failure":
        return
    print(f"Retrying unassigned macOS job {job['id']}", flush=True)
    subprocess.run(["gh", "api", "--method", "POST",
                    f"{root}/actions/jobs/{job['id']}/rerun"], check=True)


if __name__ == "__main__":
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    retry(event["workflow_run"], os.environ["GITHUB_REPOSITORY"])
