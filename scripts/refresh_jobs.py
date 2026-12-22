#!/usr/bin/env python3
"""Refresh stored Rustkins job definitions from the latest repository Jenkinsfiles.

Usage:
  python3 scripts/refresh_jobs.py [--jobs-dir DIR] [--cache-dir DIR]
      [--only JOB ...] [--dry-run] [--api-url URL]
      [--api-token TOKEN | --api-token-file FILE]

For each job file in the jobs directory, the script reads the git URL and
branch from the job's checkout step, fetches the Jenkinsfile from the latest
commit on that branch, translates it with scripts/import_jenkins.py, and
  writes the job file only when the definition changed. Job-specific translators
(Averto, Homelab, MauricioOtta, Simple-Social-Thing) and the runtime skip guard
for Mobile checks stages match the original import.

Job descriptions and checkout credentials are kept. When a stored checkout has
no credential, the default credential for its repository host is used.
Freestyle jobs that were imported from Jenkins XML instead of a Jenkinsfile
are skipped.

When --api-url (or RUSTKINS_API_URL) is set, changed jobs are also sent to the
running Rustkins server with PUT /api/jobs/{name}. Set RUSTKINS_API_TOKEN (or
--api-token/--api-token-file) for an authenticated server. If the API rejects
a job, the stored job file stays unchanged. Use --check to exit non-zero when
any job would change.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Iterable

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import import_jenkins  # noqa: E402

DEFAULT_JOBS_DIR = SCRIPT_DIR.parent / "rustkins-data" / "jobs"
FREESTYLE_JOBS = {
    "Deploy-Api.SitesOnPurpose.com": "freestyle job translated from Jenkins config XML",
    "Deploy-DellsDanceCenter.com": "freestyle job translated from Jenkins config XML",
    "deploy-SummariHub.com": "Jenkins matrix job without builders (no Jenkinsfile)",
}
GIT_TIMEOUT_SECS = 180
API_TIMEOUT_SECS = 30


class RefreshError(Exception):
    pass


@dataclass
class JobResult:
    name: str
    status: str  # updated, would-update, unchanged, skipped, failed
    detail: str = ""
    stages: int = 0


def default_cache_dir() -> Path:
    return Path(tempfile.gettempdir()) / "rustkins-refresh-cache"


def find_checkout_git(job: dict[str, Any]) -> dict[str, Any] | None:
    """Return the first git spec in the job pipeline."""

    def walk(value: Any) -> dict[str, Any] | None:
        if isinstance(value, dict):
            git = value.get("git")
            if isinstance(git, dict) and isinstance(git.get("url"), str):
                return git
            for child in value.values():
                found = walk(child)
                if found is not None:
                    return found
        elif isinstance(value, list):
            for child in value:
                found = walk(child)
                if found is not None:
                    return found
        return None

    return walk(job.get("pipeline", {}))


def find_checkout(job: dict[str, Any]) -> tuple[str, str] | None:
    """Return the git URL and branch from the first git step in the job."""
    git = find_checkout_git(job)
    if git is None:
        return None
    branch = git.get("branch")
    return git["url"], branch if isinstance(branch, str) and branch else "master"


def cache_repo_path(cache_dir: Path, remote: str) -> Path:
    digest = hashlib.sha256(remote.encode("utf-8")).hexdigest()[:16]
    return cache_dir / f"{digest}.git"


def fetch_jenkinsfile(
    remote: str,
    branch: str,
    cache_dir: Path,
    jenkinsfile_path: str = "Jenkinsfile",
    timeout: int = GIT_TIMEOUT_SECS,
) -> str:
    """Fetch the latest Jenkinsfile from a remote branch using a bare git cache."""
    git_dir = cache_repo_path(cache_dir, remote)
    cache_dir.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ)
    env["GIT_TERMINAL_PROMPT"] = "0"
    try:
        if not (git_dir / "HEAD").exists():
            if git_dir.exists():
                shutil.rmtree(git_dir, ignore_errors=True)
            # Clone instead of init so the cache uses the remote object format
            # (some repositories use SHA-256 refs).
            clone = subprocess.run(
                [
                    "git",
                    "clone",
                    "--bare",
                    "--quiet",
                    "--depth",
                    "1",
                    "--branch",
                    branch,
                    "--single-branch",
                    remote,
                    str(git_dir),
                ],
                capture_output=True,
                text=True,
                env=env,
                timeout=timeout,
            )
            if clone.returncode != 0:
                detail = clone.stderr.strip() or clone.stdout.strip()
                raise RefreshError(f"git clone {remote} ({branch}) failed: {detail}")
            ref = f"refs/heads/{branch}"
        else:
            ref = f"refs/remotes/origin/{branch}"
            fetch = subprocess.run(
                [
                    "git",
                    f"--git-dir={git_dir}",
                    "fetch",
                    "--quiet",
                    "--depth",
                    "1",
                    "--force",
                    remote,
                    f"+refs/heads/{branch}:{ref}",
                ],
                capture_output=True,
                text=True,
                env=env,
                timeout=timeout,
            )
            if fetch.returncode != 0:
                detail = fetch.stderr.strip() or fetch.stdout.strip()
                raise RefreshError(f"git fetch {remote} ({branch}) failed: {detail}")
        show = subprocess.run(
            [
                "git",
                f"--git-dir={git_dir}",
                "show",
                f"{ref}:{jenkinsfile_path}",
            ],
            capture_output=True,
            text=True,
            env=env,
            timeout=timeout,
        )
        if show.returncode != 0:
            detail = show.stderr.strip() or show.stdout.strip()
            raise RefreshError(
                f"cannot read {jenkinsfile_path} from {remote} ({branch}): {detail}"
            )
        return show.stdout
    except FileNotFoundError as error:
        raise RefreshError("git is not installed or not on PATH") from error
    except subprocess.TimeoutExpired as error:
        raise RefreshError(f"git timed out for {remote} ({branch})") from error


def repair_simple_social_jenkinsfile(text: str) -> str:
    """Add the missing closing brace before post {} in the Simple-Social Jenkinsfile."""
    repaired: list[str] = []
    for line in text.splitlines():
        if line == "  post {":
            repaired.append("  }")
        repaired.append(line)
    return "\n".join(repaired)


def apply_flutter_guard(job: dict[str, Any]) -> None:
    """Replace the Mobile checks skip condition with a runtime flutter check."""
    guard = (
        "if ! command -v flutter >/dev/null 2>&1; then\n"
        '  echo "Skipping Mobile checks: flutter is not installed"\n'
        "  exit 0\n"
        "fi\n"
    )

    def patch_mobile(stages: list[dict[str, Any]]) -> None:
        for stage in stages:
            if stage.get("name") == "Mobile checks":
                stage.pop("when", None)
                for step in stage.get("steps", []):
                    step.pop("when", None)
                    if "sh" in step:
                        step["sh"] = guard + step["sh"]
            patch_mobile(stage.get("parallel", []))

    patch_mobile(job["pipeline"]["stages"])


def translate_refreshed_job(
    job_name: str,
    jenkinsfile_text: str,
    remote: str,
    branch: str,
) -> tuple[dict[str, Any], list[str]]:
    """Translate one repository Jenkinsfile into a Rustkins job definition."""
    if job_name == "Simple-Social-Thing":
        try:
            program = import_jenkins.parse_jenkinsfile(jenkinsfile_text)
        except import_jenkins.TranslationError:
            program = import_jenkins.parse_jenkinsfile(
                repair_simple_social_jenkinsfile(jenkinsfile_text)
            )
    else:
        program = import_jenkins.parse_jenkinsfile(jenkinsfile_text)
    if job_name == "Averto.work":
        result = import_jenkins.translate_averto(job_name, remote, branch)
    elif job_name == "MauricioOtta.com":
        result = import_jenkins.translate_mauriciootta(job_name, remote, branch)
    elif job_name == "Homelab":
        result = import_jenkins.translate_homelab(program, job_name, remote, branch)
    elif job_name == "Simple-Social-Thing":
        result = import_jenkins.translate_simple_social_program(
            program, job_name, remote, branch
        )
    else:
        result = import_jenkins.translate_program(program, job_name, remote, branch, None)
    job = result.job
    apply_flutter_guard(job)
    job["name"] = job_name
    return job, list(result.notes)


def checkout_credential(remote: str) -> str | None:
    """Return the Rustkins checkout credential used for a repository host."""
    if "github.com" in remote:
        return "brain-jenkins-private-key"
    if "gitlab.com" in remote:
        return "Jenkins-private-key"
    return None


def merge_job_metadata(translated: dict[str, Any], previous: dict[str, Any]) -> dict[str, Any]:
    """Keep the stored description and checkout credential, refresh the pipeline."""
    previous_git = find_checkout_git(previous)
    translated_git = find_checkout_git(translated)
    if translated_git is not None and not translated_git.get("credentials"):
        credential = None
        if previous_git is not None:
            old = previous_git.get("credentials")
            if isinstance(old, str) and old:
                credential = old
        if credential is None:
            credential = checkout_credential(str(translated_git.get("url", "")))
        if credential is not None:
            translated_git["credentials"] = credential
    merged: dict[str, Any] = {"name": translated["name"]}
    description = previous.get("description")
    if isinstance(description, str) and description:
        merged["description"] = description
    merged["pipeline"] = translated["pipeline"]
    max_concurrent = translated.get("max_concurrent")
    if max_concurrent:
        merged["max_concurrent"] = max_concurrent
    parameters = translated.get("parameters") or []
    if parameters:
        merged["parameters"] = parameters
    return merged


def canonical(value: Any) -> Any:
    """Drop empty optional fields so stored and translated jobs compare equal."""
    if isinstance(value, dict):
        result: dict[str, Any] = {}
        for key, item in value.items():
            if item is None:
                continue
            if isinstance(item, (list, dict)) and not item:
                continue
            result[key] = canonical(item)
        return result
    if isinstance(value, list):
        return [canonical(item) for item in value]
    return value


def write_json_atomic(path: Path, value: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = path.with_name(path.name + ".tmp")
    tmp_path.write_text(json.dumps(value, indent=2) + "\n")
    os.replace(tmp_path, path)


def put_job(api_url: str, job: dict[str, Any], token: str | None = None) -> None:
    """Send one changed job to the Rustkins API with PUT /api/jobs/{name}."""
    url = api_url.rstrip("/") + "/api/jobs/" + urllib.parse.quote(job["name"], safe="")
    payload = {
        "description": job.get("description"),
        "pipeline": job["pipeline"],
        "max_concurrent": job.get("max_concurrent"),
        "parameters": job.get("parameters") or [],
    }
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers=headers,
        method="PUT",
    )
    try:
        with urllib.request.urlopen(request, timeout=API_TIMEOUT_SECS) as response:
            if response.status >= 300:
                raise RefreshError(f"PUT {url} failed with HTTP {response.status}")
    except urllib.error.HTTPError as error:
        try:
            detail = error.read(500).decode("utf-8", errors="replace").strip()
        finally:
            error.close()
        message = f"PUT {url} failed: HTTP {error.code}"
        if detail:
            message += f": {detail}"
        if error.code == 401 and not token:
            message += " (set RUSTKINS_API_TOKEN or --api-token)"
        raise RefreshError(message) from error
    except urllib.error.URLError as error:
        raise RefreshError(f"PUT {url} failed: {error.reason}") from error


def refresh_jobs(
    jobs_dir: Path | str,
    *,
    cache_dir: Path | str | None = None,
    fetcher: Callable[[str, str], str] | None = None,
    only: Iterable[str] | None = None,
    dry_run: bool = False,
    api_url: str | None = None,
    api_token: str | None = None,
) -> list[JobResult]:
    """Refresh every stored job file from its repository's latest Jenkinsfile."""
    jobs_path = Path(jobs_dir)
    if not jobs_path.is_dir():
        raise RefreshError(f"jobs directory does not exist: {jobs_path}")
    cache_path = Path(cache_dir) if cache_dir is not None else default_cache_dir()
    fetch = fetcher or (lambda remote, branch: fetch_jenkinsfile(remote, branch, cache_path))
    wanted = set(only) if only is not None else None
    available: set[str] = set()
    results: list[JobResult] = []
    for path in sorted(jobs_path.glob("*.json")):
        try:
            previous = json.loads(path.read_text())
        except (OSError, json.JSONDecodeError) as error:
            results.append(JobResult(path.stem, "failed", f"cannot read job file: {error}"))
            continue
        name = previous.get("name") if isinstance(previous, dict) else None
        if not isinstance(name, str) or not name:
            name = path.stem
        if wanted is not None:
            available.add(name)
            if name not in wanted:
                continue
        if name in FREESTYLE_JOBS:
            results.append(JobResult(name, "skipped", FREESTYLE_JOBS[name]))
            continue
        checkout = find_checkout(previous) if isinstance(previous, dict) else None
        if checkout is None:
            results.append(JobResult(name, "skipped", "no git checkout in stored job"))
            continue
        remote, branch = checkout
        try:
            jenkinsfile_text = fetch(remote, branch)
            translated, notes = translate_refreshed_job(name, jenkinsfile_text, remote, branch)
            refreshed = merge_job_metadata(translated, previous)
        except Exception as error:  # noqa: BLE001 - report every job failure
            results.append(JobResult(name, "failed", str(error)))
            continue
        stages = len(refreshed["pipeline"].get("stages", []))
        if canonical(previous) == canonical(refreshed):
            results.append(JobResult(name, "unchanged", stages=stages))
            continue
        if dry_run:
            results.append(JobResult(name, "would-update", "; ".join(notes), stages))
            continue
        if api_url:
            try:
                put_job(api_url, refreshed, api_token)
            except RefreshError as error:
                results.append(JobResult(name, "failed", str(error)))
                continue
        try:
            write_json_atomic(path, refreshed)
        except OSError as error:
            results.append(JobResult(name, "failed", f"cannot write job file: {error}"))
            continue
        results.append(JobResult(name, "updated", "; ".join(notes), stages))
    if wanted is not None:
        for missing in sorted(wanted - available):
            results.append(JobResult(missing, "failed", "job not found in jobs directory"))
    return results


def resolve_token(api_token: str | None, token_file: str | None) -> str | None:
    if api_token:
        return api_token
    if token_file:
        try:
            token = Path(token_file).read_text().strip()
        except OSError as error:
            raise RefreshError(f"cannot read token file: {error}") from error
        return token or None
    token = os.environ.get("RUSTKINS_API_TOKEN", "").strip()
    return token or None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Refresh stored Rustkins jobs from the latest repository Jenkinsfiles"
    )
    parser.add_argument(
        "--jobs-dir",
        default=str(DEFAULT_JOBS_DIR),
        help="Stored jobs directory (default: rustkins-data/jobs)",
    )
    parser.add_argument(
        "--cache-dir",
        default=None,
        help="Git cache directory (default: system temp/rustkins-refresh-cache)",
    )
    parser.add_argument(
        "--only",
        action="append",
        default=None,
        metavar="JOB",
        help="Refresh only this job name (repeatable)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Report jobs that would change without writing or calling the API",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Like --dry-run, but exit 1 when any job would change",
    )
    parser.add_argument(
        "--api-url",
        default=os.environ.get("RUSTKINS_API_URL") or None,
        help="Rustkins API base URL for live updates (default: RUSTKINS_API_URL)",
    )
    parser.add_argument(
        "--api-token",
        default=None,
        help="Rustkins API token (default: RUSTKINS_API_TOKEN)",
    )
    parser.add_argument(
        "--api-token-file",
        default=None,
        help="File that contains the Rustkins API token",
    )
    args = parser.parse_args(argv)
    try:
        token = resolve_token(args.api_token, args.api_token_file)
        results = refresh_jobs(
            args.jobs_dir,
            cache_dir=args.cache_dir,
            only=args.only,
            dry_run=args.dry_run or args.check,
            api_url=args.api_url,
            api_token=token,
        )
    except RefreshError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    for result in results:
        if result.status == "updated":
            label = "UPDATED"
        elif result.status == "would-update":
            label = "WOULD UPDATE"
        elif result.status == "unchanged":
            label = "UNCHANGED"
        elif result.status == "skipped":
            label = "SKIPPED"
        else:
            label = "FAILED"
        line = result.name
        if result.status in ("updated", "would-update"):
            line += f" ({result.stages} stages)"
        if result.detail:
            line += f": {result.detail}"
        print(f"{label} {line}")
    counts = {status: 0 for status in ("updated", "would-update", "unchanged", "skipped", "failed")}
    for result in results:
        counts[result.status] = counts.get(result.status, 0) + 1
    summary = " ".join(f"{key}={value}" for key, value in counts.items() if value or key == "failed")
    print(f"Summary: {summary}")
    if counts["failed"] or (args.check and counts["would-update"]):
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
