#!/usr/bin/env python3
"""Regression tests for scripts/import_jenkins.py."""

from __future__ import annotations

import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import import_jenkins


def iter_sh_steps(value: object):
    if isinstance(value, dict):
        script = value.get("sh")
        if isinstance(script, str):
            yield script
        for child in value.values():
            yield from iter_sh_steps(child)
    elif isinstance(value, list):
        for child in value:
            yield from iter_sh_steps(child)


class ImporterShellCompatibilityTests(unittest.TestCase):
    def assert_posix_sh_steps(self, job: dict) -> None:
        scripts = list(iter_sh_steps(job))
        self.assertTrue(scripts)
        for script in scripts:
            self.assertNotIn("pipefail", script)
            result = subprocess.run(
                ["/bin/sh", "-n"],
                input=script,
                text=True,
                capture_output=True,
            )
            self.assertEqual(
                result.returncode,
                0,
                f"/bin/sh syntax error: {result.stderr}\n{script}",
            )

    def test_mauriciootta_inline_steps_are_posix_sh_compatible(self) -> None:
        result = import_jenkins.translate_mauriciootta(
            "MauricioOtta.com", None, "master"
        )
        self.assert_posix_sh_steps(result.job)
        stages = {stage["name"]: stage for stage in result.job["pipeline"]["stages"]}
        resolve_step = stages["Resolve Deploy Env"]["steps"][0]["sh"]
        provision_step = stages["Preview: Provision DB"]["steps"][0]["sh"]
        self.assertEqual(resolve_step.strip().splitlines()[0], "set -eu")
        self.assertEqual(provision_step.strip().splitlines()[0], "set -eu")

    def test_generated_resolve_env_step_runs_under_bin_sh(self) -> None:
        result = import_jenkins.translate_mauriciootta(
            "MauricioOtta.com", None, "master"
        )
        stages = {stage["name"]: stage for stage in result.job["pipeline"]["stages"]}
        resolve_step = stages["Resolve Deploy Env"]["steps"][0]["sh"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            devops = root / "devops"
            devops.mkdir()
            helper = devops / "resolve-deploy-env.sh"
            helper.write_text(
                "#!/bin/sh\nprintf 'export DEPLOY_ENV=production\\n'\n"
            )
            helper.chmod(helper.stat().st_mode | stat.S_IXUSR)
            env_file = root / "runtime.env"
            env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "RUSTKINS_ENV_FILE": str(env_file),
                "BRANCH_NAME": "master",
            }
            proc = subprocess.run(
                ["/bin/sh", "-c", resolve_step],
                cwd=root,
                env=env,
                text=True,
                capture_output=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(env_file.read_text().strip(), "DEPLOY_ENV=production")
            self.assertIn("DEPLOY_ENV=production BRANCH=master", proc.stdout)

    def test_averto_inline_steps_are_posix_sh_compatible(self) -> None:
        result = import_jenkins.translate_averto("Averto", None, "main")
        self.assert_posix_sh_steps(result.job)


if __name__ == "__main__":
    unittest.main()
