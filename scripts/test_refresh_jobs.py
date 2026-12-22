#!/usr/bin/env python3
"""Tests for scripts/refresh_jobs.py."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import refresh_jobs



def jenkinsfile(command: str, *, options: str = "") -> str:
    return f"""pipeline {{
  agent any
{options}  stages {{
    stage('Build') {{
      steps {{
        sh '{command}'
      }}
    }}
  }}
}}
"""


class RefreshJobsTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.jobs_dir = self.root / "jobs"
        self.jobs_dir.mkdir()
        self.cache_dir = self.root / "cache"
        self.repo = self.root / "repo"
        self._git("init", "-q", "-b", "master", str(self.repo))
        self._git("-C", str(self.repo), "config", "user.email", "test@example.com")
        self._git("-C", str(self.repo), "config", "user.name", "Test User")
        self.remote = self.repo.as_uri()

    def _git(self, *args: str) -> str:
        proc = subprocess.run(
            ["git", *args], capture_output=True, text=True, check=True
        )
        return proc.stdout

    def _commit_jenkinsfile(self, text: str, message: str) -> None:
        (self.repo / "Jenkinsfile").write_text(text)
        self._git("-C", str(self.repo), "add", "Jenkinsfile")
        self._git("-C", str(self.repo), "commit", "-q", "-m", message)

    def _stored_job(
        self, name: str, text: str, *, extra: dict | None = None
    ) -> dict:
        translated, _ = refresh_jobs.translate_refreshed_job(
            name, text, self.remote, "master"
        )
        previous = {"name": name, **(extra or {})}
        job = refresh_jobs.merge_job_metadata(translated, previous)
        refresh_jobs.write_json_atomic(self.jobs_dir / f"{name}.json", job)
        return job

    def _read_job(self, name: str) -> dict:
        return json.loads((self.jobs_dir / f"{name}.json").read_text())

    def _start_http_server(self, handler: type[BaseHTTPRequestHandler]) -> str:
        server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_address[1]}"

    def _steps(self, job: dict) -> list[dict]:
        steps: list[dict] = []
        for stage in job["pipeline"]["stages"]:
            steps.extend(stage.get("steps", []))
        return steps

    def test_refresh_updates_stored_job_from_latest_commit(self) -> None:
        self._commit_jenkinsfile(jenkinsfile("echo version-one"), "v1")
        self._stored_job("demo-job", jenkinsfile("echo version-one"))
        self._commit_jenkinsfile(jenkinsfile("echo version-two"), "v2")

        results = refresh_jobs.refresh_jobs(self.jobs_dir, cache_dir=self.cache_dir)

        self.assertEqual(len(results), 1)
        self.assertEqual(results[0].status, "updated", results[0].detail)
        job = self._read_job("demo-job")
        scripts = [step["sh"] for step in self._steps(job) if "sh" in step]
        self.assertIn("echo version-two", scripts)
        self.assertNotIn("echo version-one", scripts)
        checkout = [step for step in self._steps(job) if "git" in step][0]
        self.assertEqual(checkout["git"]["url"], self.remote)
        self.assertEqual(checkout["git"]["branch"], "master")

        second = refresh_jobs.refresh_jobs(self.jobs_dir, cache_dir=self.cache_dir)
        self.assertEqual(second[0].status, "unchanged")

    def test_unchanged_job_keeps_file_bytes(self) -> None:
        self._commit_jenkinsfile(jenkinsfile("echo same"), "v1")
        job = self._stored_job("demo-job", jenkinsfile("echo same"))
        path = self.jobs_dir / "demo-job.json"
        custom = json.dumps(job, indent=4)
        path.write_text(custom)

        results = refresh_jobs.refresh_jobs(self.jobs_dir, cache_dir=self.cache_dir)

        self.assertEqual(results[0].status, "unchanged")
        self.assertEqual(path.read_text(), custom)

    def test_refresh_keeps_description_credentials_and_uses_concurrency(self) -> None:
        self._commit_jenkinsfile(jenkinsfile("echo one"), "v1")
        job = self._stored_job(
            "demo-job", jenkinsfile("echo one"), extra={"description": "Keep me"}
        )
        checkout = refresh_jobs.find_checkout_git(job)
        checkout["credentials"] = "Jenkins-private-key"
        refresh_jobs.write_json_atomic(self.jobs_dir / "demo-job.json", job)
        options = "  options {\n    disableConcurrentBuilds()\n  }\n"
        self._commit_jenkinsfile(jenkinsfile("echo two", options=options), "v2")

        results = refresh_jobs.refresh_jobs(self.jobs_dir, cache_dir=self.cache_dir)

        self.assertEqual(results[0].status, "updated", results[0].detail)
        refreshed = self._read_job("demo-job")
        self.assertEqual(refreshed["description"], "Keep me")
        self.assertEqual(refreshed["max_concurrent"], 1)
        self.assertEqual(
            refresh_jobs.find_checkout_git(refreshed)["credentials"],
            "Jenkins-private-key",
        )
        scripts = [step["sh"] for step in self._steps(refreshed) if "sh" in step]
        self.assertIn("echo two", scripts)

    def test_bad_jenkinsfile_keeps_previous_job(self) -> None:
        self._commit_jenkinsfile(jenkinsfile("echo good"), "v1")
        self._stored_job("demo-job", jenkinsfile("echo good"))
        path = self.jobs_dir / "demo-job.json"
        before = path.read_text()
        self._commit_jenkinsfile("pipeline { stages { stage('Broken') {", "broken")

        results = refresh_jobs.refresh_jobs(self.jobs_dir, cache_dir=self.cache_dir)

        self.assertEqual(results[0].status, "failed")
        self.assertTrue(results[0].detail)
        self.assertEqual(path.read_text(), before)

    def test_fetch_failure_keeps_previous_job(self) -> None:
        self._stored_job("demo-job", jenkinsfile("echo old"))
        path = self.jobs_dir / "demo-job.json"
        before = path.read_text()

        def failing_fetcher(remote: str, branch: str) -> str:
            raise refresh_jobs.RefreshError(f"git fetch {remote} ({branch}) failed: nope")

        results = refresh_jobs.refresh_jobs(
            self.jobs_dir, fetcher=failing_fetcher, cache_dir=self.cache_dir
        )

        self.assertEqual(results[0].status, "failed")
        self.assertIn("nope", results[0].detail)
        self.assertEqual(path.read_text(), before)

    def test_dry_run_reports_change_without_writing(self) -> None:
        self._commit_jenkinsfile(jenkinsfile("echo v1"), "v1")
        self._stored_job("demo-job", jenkinsfile("echo v1"))
        path = self.jobs_dir / "demo-job.json"
        before = path.read_text()
        self._commit_jenkinsfile(jenkinsfile("echo v2"), "v2")

        results = refresh_jobs.refresh_jobs(
            self.jobs_dir, cache_dir=self.cache_dir, dry_run=True
        )

        self.assertEqual(results[0].status, "would-update")
        self.assertEqual(path.read_text(), before)

    def test_skips_freestyle_and_jobs_without_checkout(self) -> None:
        freestyle = {
            "name": "Deploy-DellsDanceCenter.com",
            "pipeline": {"stages": [{"name": "Build", "steps": [{"sh": "echo hi"}]}]},
        }
        no_checkout = {
            "name": "local-only",
            "pipeline": {"stages": [{"name": "Run", "steps": [{"sh": "echo hi"}]}]},
        }
        refresh_jobs.write_json_atomic(
            self.jobs_dir / "Deploy-DellsDanceCenter.com.json", freestyle
        )
        refresh_jobs.write_json_atomic(self.jobs_dir / "local-only.json", no_checkout)

        def must_not_fetch(remote: str, branch: str) -> str:
            raise AssertionError("fetch should not run for skipped jobs")

        results = refresh_jobs.refresh_jobs(
            self.jobs_dir, fetcher=must_not_fetch, cache_dir=self.cache_dir
        )

        self.assertEqual([result.status for result in results], ["skipped", "skipped"])
        self.assertEqual(
            self._read_job("Deploy-DellsDanceCenter.com"),
            freestyle,
        )
        self.assertEqual(self._read_job("local-only"), no_checkout)

    def test_special_translator_and_flutter_guard(self) -> None:
        self._commit_jenkinsfile(jenkinsfile("echo any"), "v1")
        text = jenkinsfile("echo any")
        averto, notes = refresh_jobs.translate_refreshed_job(
            "Averto.work", text, self.remote, "master"
        )
        self.assertIn("Averto job-specific translation built", notes)
        self.assertIn(
            "Backend unit tests / build / frontend deploy",
            [stage["name"] for stage in averto["pipeline"]["stages"]],
        )

        with_post = """pipeline {
  agent any
  stages {
    stage('Run') {
      steps {
        sh 'echo ok'
      }
    }
  }
  post {
    always {
      echo 'done'
    }
  }
}
"""
        simple, _ = refresh_jobs.translate_refreshed_job(
            "Simple-Social-Thing", with_post, self.remote, "master"
        )
        self.assertEqual(list(simple["pipeline"]["post"]), ["always"])
        family = refresh_jobs.repair_simple_social_jenkinsfile(
            "pipeline {\n  stages {\n  }\n  post {\n  }\n}\n"
        )
        self.assertIn("  }\n  }\n  post {", family)

        flutter = {
            "name": "Flutter-Base-App",
            "pipeline": {
                "stages": [
                    {
                        "name": "Checks",
                        "parallel": [
                            {
                                "name": "Mobile checks",
                                "when": "false",
                                "steps": [{"sh": "flutter test", "when": "false"}],
                            }
                        ],
                    }
                ]
            },
        }
        refresh_jobs.apply_flutter_guard(flutter)
        mobile = flutter["pipeline"]["stages"][0]["parallel"][0]
        self.assertNotIn("when", mobile)
        self.assertNotIn("when", mobile["steps"][0])
        self.assertIn(
            'if ! command -v flutter >/dev/null 2>&1; then\n  echo "Skipping Mobile checks: flutter is not installed"',
            mobile["steps"][0]["sh"],
        )
        self.assertTrue(mobile["steps"][0]["sh"].endswith("flutter test"))
        self.assertEqual(
            refresh_jobs.checkout_credential("git@github.com:org/repo.git"),
            "brain-jenkins-private-key",
        )
        self.assertEqual(
            refresh_jobs.checkout_credential("git@gitlab.com:org/repo.git"),
            "Jenkins-private-key",
        )
        self.assertIsNone(refresh_jobs.checkout_credential("file:///tmp/repo"))

    def test_api_sync_sends_update_and_token(self) -> None:
        requests: list[tuple[str, str | None, dict]] = []

        class Handler(BaseHTTPRequestHandler):
            def do_PUT(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length))
                requests.append((self.path, self.headers.get("Authorization"), body))
                payload = b"{}"
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format: str, *args: object) -> None:
                return

        api_url = self._start_http_server(Handler)

        self._commit_jenkinsfile(jenkinsfile("echo v1"), "v1")
        self._stored_job("demo.job", jenkinsfile("echo v1"))
        self._commit_jenkinsfile(jenkinsfile("echo v2"), "v2")

        results = refresh_jobs.refresh_jobs(
            self.jobs_dir,
            cache_dir=self.cache_dir,
            api_url=api_url,
            api_token="test-token",
        )

        self.assertEqual(results[0].status, "updated", results[0].detail)
        self.assertEqual(len(requests), 1)
        path, authorization, body = requests[0]
        self.assertEqual(path, "/api/jobs/demo.job")
        self.assertEqual(authorization, "Bearer test-token")
        self.assertEqual(
            set(body),
            {"description", "pipeline", "max_concurrent", "parameters"},
        )
        self.assertEqual(body["parameters"], [])
        scripts = [
            step["sh"]
            for stage in body["pipeline"]["stages"]
            for step in stage.get("steps", [])
            if "sh" in step
        ]
        self.assertIn("echo v2", scripts)

    def test_api_failure_keeps_stored_job(self) -> None:
        class Handler(BaseHTTPRequestHandler):
            def do_PUT(self) -> None:
                payload = b'{"error":"invalid API token"}'
                self.send_response(401)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format: str, *args: object) -> None:
                return

        api_url = self._start_http_server(Handler)

        self._commit_jenkinsfile(jenkinsfile("echo v1"), "v1")
        self._stored_job("demo-job", jenkinsfile("echo v1"))
        path = self.jobs_dir / "demo-job.json"
        before = path.read_text()
        self._commit_jenkinsfile(jenkinsfile("echo v2"), "v2")

        results = refresh_jobs.refresh_jobs(
            self.jobs_dir,
            cache_dir=self.cache_dir,
            api_url=api_url,
            api_token="wrong-token",
        )

        self.assertEqual(results[0].status, "failed")
        self.assertIn("401", results[0].detail)
        self.assertEqual(path.read_text(), before)

    def test_checkout_credential_precedence(self) -> None:
        translated = {
            "name": "demo",
            "pipeline": {
                "stages": [
                    {
                        "name": "Checkout",
                        "steps": [
                            {"git": {"url": "git@github.com:org/repo.git", "branch": "master"}}
                        ],
                    }
                ]
            },
        }
        previous = {
            "name": "demo",
            "pipeline": {
                "stages": [
                    {
                        "name": "Checkout",
                        "steps": [
                            {
                                "git": {
                                    "url": "git@github.com:org/repo.git",
                                    "branch": "master",
                                    "credentials": "custom-key",
                                }
                            }
                        ],
                    }
                ]
            },
        }
        translated_fresh = json.loads(json.dumps(translated))
        kept = refresh_jobs.merge_job_metadata(translated, previous)
        self.assertEqual(
            refresh_jobs.find_checkout_git(kept)["credentials"], "custom-key"
        )
        filled = refresh_jobs.merge_job_metadata(translated_fresh, {"name": "demo"})
        self.assertEqual(
            refresh_jobs.find_checkout_git(filled)["credentials"],
            "brain-jenkins-private-key",
        )

    def test_sha256_repository_is_refreshed(self) -> None:
        sha_repo = self.root / "sha-repo"
        self._git("init", "-q", "-b", "master", "--object-format=sha256", str(sha_repo))
        self._git("-C", str(sha_repo), "config", "user.email", "test@example.com")
        self._git("-C", str(sha_repo), "config", "user.name", "Test User")
        remote = sha_repo.as_uri()
        old = jenkinsfile("echo sha-v1")
        (sha_repo / "Jenkinsfile").write_text(old)
        self._git("-C", str(sha_repo), "add", "Jenkinsfile")
        self._git("-C", str(sha_repo), "commit", "-q", "-m", "v1")
        translated, _ = refresh_jobs.translate_refreshed_job(
            "sha-job", old, remote, "master"
        )
        refresh_jobs.write_json_atomic(
            self.jobs_dir / "sha-job.json",
            refresh_jobs.merge_job_metadata(translated, {"name": "sha-job"}),
        )
        new = jenkinsfile("echo sha-v2")
        (sha_repo / "Jenkinsfile").write_text(new)
        self._git("-C", str(sha_repo), "add", "Jenkinsfile")
        self._git("-C", str(sha_repo), "commit", "-q", "-m", "v2")

        results = refresh_jobs.refresh_jobs(self.jobs_dir, cache_dir=self.cache_dir)

        self.assertEqual(results[0].status, "updated", results[0].detail)
        job = self._read_job("sha-job")
        scripts = [step["sh"] for step in self._steps(job) if "sh" in step]
        self.assertIn("echo sha-v2", scripts)

    def test_only_unknown_job_is_reported(self) -> None:
        results = refresh_jobs.refresh_jobs(
            self.jobs_dir, only=["missing-job"], dry_run=True
        )
        self.assertEqual(len(results), 1)
        self.assertEqual(results[0].name, "missing-job")
        self.assertEqual(results[0].status, "failed")
        self.assertIn("not found", results[0].detail)

    def test_check_mode_returns_one_on_drift(self) -> None:
        self._commit_jenkinsfile(jenkinsfile("echo v1"), "v1")
        self._stored_job("demo-job", jenkinsfile("echo v1"))
        path = self.jobs_dir / "demo-job.json"
        before = path.read_text()
        self._commit_jenkinsfile(jenkinsfile("echo v2"), "v2")

        code = refresh_jobs.main(
            [
                "--jobs-dir",
                str(self.jobs_dir),
                "--cache-dir",
                str(self.cache_dir),
                "--check",
            ]
        )

        self.assertEqual(code, 1)
        self.assertEqual(path.read_text(), before)

    def test_main_returns_one_on_failure(self) -> None:
        self._commit_jenkinsfile(jenkinsfile("echo v1"), "v1")
        self._stored_job("demo-job", jenkinsfile("echo v1"))
        self._commit_jenkinsfile("pipeline { stages { stage('Broken') {", "broken")

        code = refresh_jobs.main(
            [
                "--jobs-dir",
                str(self.jobs_dir),
                "--cache-dir",
                str(self.cache_dir),
            ]
        )

        self.assertEqual(code, 1)

    def test_main_returns_zero_after_refresh(self) -> None:
        self._commit_jenkinsfile(jenkinsfile("echo v1"), "v1")
        self._stored_job("demo-job", jenkinsfile("echo v1"))
        self._commit_jenkinsfile(jenkinsfile("echo v2"), "v2")

        code = refresh_jobs.main(
            [
                "--jobs-dir",
                str(self.jobs_dir),
                "--cache-dir",
                str(self.cache_dir),
            ]
        )

        self.assertEqual(code, 0)
        job = self._read_job("demo-job")
        scripts = [step["sh"] for step in self._steps(job) if "sh" in step]
        self.assertIn("echo v2", scripts)


if __name__ == "__main__":
    unittest.main()
