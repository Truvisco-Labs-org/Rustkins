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


def homelab_job() -> dict:
    stage_names = [
        "Test",
        "Build Backend",
        "Install publicip timer on crash",
        "Deploy nginx-watcher to crash",
        "Deploy wildcard nginx and DNS updater to book14",
        "Deploy wildcard nginx to book16",
        "Deploy Backend to crash",
        "Deploy n8n to crash",
        "Ensure Production DNS",
        "Deploy Frontend to Cloudflare",
    ]
    body = "\n".join(
        f"    stage('{name}') {{\n      steps {{ sh 'echo {index}' }}\n    }}"
        for index, name in enumerate(stage_names)
    )
    jenkinsfile = f"pipeline {{\n  agent any\n  stages {{\n{body}\n  }}\n}}\n"
    program = import_jenkins.parse_jenkinsfile(jenkinsfile)
    return import_jenkins.translate_homelab(
        program, "homelab", "git@example/homelab.git", "master"
    ).job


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

    def test_averto_health_check_binds_backend_origin(self) -> None:
        result = import_jenkins.translate_averto("Averto", None, "main")
        stages = {stage["name"]: stage for stage in result.job["pipeline"]["stages"]}
        step = stages["Health check (prod smoke)"]["steps"][0]
        self.assertEqual(
            step.get("credentials"),
            [
                {
                    "id": "prod-backend-origin-averto",
                    "env": "BACKEND_ORIGIN",
                }
            ],
        )

    def test_homelab_inline_steps_are_posix_sh_compatible(self) -> None:
        job = homelab_job()
        self.assert_posix_sh_steps(job)
        stages = {stage["name"]: stage for stage in job["pipeline"]["stages"]}
        generated_stage_names = [
            "Build Tools",
            "Check Host Connectivity",
            "Deploy Tools",
            "Verify dbtool",
            "Verify env-anonymizer",
            "Deploy wildcard nginx and DNS updater to book14",
            "Deploy wildcard nginx to book16",
            "Deploy pg-watcher to postgres nodes",
            "Deploy n8n to crash",
            "Deploy PostgreSQL Nodes",
        ]
        for stage_name in generated_stage_names:
            script = stages[stage_name]["steps"][0]["sh"]
            self.assertEqual(script.strip().splitlines()[0], "set -eu")

    def test_triple_single_sh_preserves_escaped_quotes_and_dollars(self) -> None:
        jenkinsfile = r"""pipeline {
  agent any
  stages {
    stage('Deploy') {
      steps {
        sh '''
          if [ \"\$healthy\" != true ]; then
            exit 1
          fi
        '''
      }
    }
  }
}
"""
        program = import_jenkins.parse_jenkinsfile(jenkinsfile)
        result = import_jenkins.translate_program(program, "deploy", None, None, None)
        script = result.job["pipeline"]["stages"][0]["steps"][0]["sh"]
        self.assertIn(r'if [ \"\$healthy\" != true ]; then', script)

    def test_generated_homelab_gate_steps_run_under_bin_sh(self) -> None:
        stages = {stage["name"]: stage for stage in homelab_job()["pipeline"]["stages"]}
        cases = {
            "Deploy wildcard nginx and DNS updater to book14":
                "Skipping book14 deployment (unreachable)",
            "Deploy wildcard nginx to book16":
                "Skipping book16 deployment (unreachable)",
            "Deploy n8n to crash":
                "Skipping n8n deployment (crash unreachable)",
            "Deploy PostgreSQL Nodes":
                "PostgreSQL multi-node deployment is disabled",
        }
        for stage_name, expected in cases.items():
            script = stages[stage_name]["steps"][0]["sh"]
            proc = subprocess.run(
                ["/bin/sh", "-c", script],
                env={"PATH": os.environ.get("PATH", "/usr/bin:/bin")},
                text=True,
                capture_output=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn(expected, proc.stdout)

    def test_map_get_identifier_default_falls_back_to_local_value(self) -> None:
        jenkinsfile = r"""def HOSTS = ['book14': '10.0.0.14']
def TARGETS = ['book14', 'newbox']
pipeline {
  agent any
  stages {
    stage('Deploy') {
      steps {
        script {
          for (host in TARGETS) {
            def sshHost = HOSTS.get(host, host)
            sh "echo ${sshHost}"
          }
        }
      }
    }
  }
}
"""
        program = import_jenkins.parse_jenkinsfile(jenkinsfile)
        result = import_jenkins.translate_program(program, "deploy", None, None, None)
        scripts = [s for s in iter_sh_steps(result.job)]
        self.assertTrue(any("echo 10.0.0.14" in s for s in scripts), scripts)
        self.assertTrue(any("echo newbox" in s for s in scripts), scripts)

    def test_uname_condition_is_evaluated_for_linux_agent(self) -> None:
        jenkinsfile = r"""pipeline {
  agent any
  stages {
    stage('Unsigned iOS artifact') {
      steps {
        script {
          if (sh(script: 'uname -s', returnStdout: true).trim() == 'Darwin') {
            sh 'echo darwin'
          } else {
            sh 'echo other'
          }
        }
      }
    }
  }
}
"""
        program = import_jenkins.parse_jenkinsfile(jenkinsfile)
        result = import_jenkins.translate_program(program, "deploy", None, None, None)
        steps = result.job["pipeline"]["stages"][0]["steps"]
        darwin = [s for s in steps if s.get("sh") == "echo darwin"][0]
        other = [s for s in steps if s.get("sh") == "echo other"][0]
        self.assertEqual(darwin.get("when"), "'Linux' == 'Darwin'")
        self.assertEqual(other.get("when"), "!('Linux' == 'Darwin')")

    def test_helper_env_argument_resolves_to_constant(self) -> None:
        jenkinsfile = r"""pipeline {
  agent any
  environment {
    DEPLOY_PATH = '/deploy/app/'
    TIMESTAMP = new Date().format("yyyyMMddHHmmss")
  }
  stages {
    stage('Deploy') {
      steps {
        script {
          deployToHost('brain', DEPLOY_PATH, TIMESTAMP)
        }
      }
    }
  }
}
def deployToHost(sshConnection, deployBasePath, timestamp) {
  def deploymentPath = "${deployBasePath}releases/${timestamp}"
  sh "ssh ${sshConnection} 'cd ${deploymentPath}'"
}
"""
        program = import_jenkins.parse_jenkinsfile(jenkinsfile)
        result = import_jenkins.translate_program(program, "deploy", None, None, None)
        scripts = list(iter_sh_steps(result.job))
        self.assertTrue(any("cd /deploy/app/releases/${TIMESTAMP}" in s for s in scripts), scripts)

    def test_static_env_in_double_quoted_sh_is_inlined(self) -> None:
        jenkinsfile = r"""pipeline {
  agent any
  environment {
    DEPLOY_HOST = 'grimlock@web1'
    DEPLOY_DIR = '/srv/app'
    DATABASE_URL = credentials('database-url-app')
  }
  stages {
    stage('Deploy') {
      steps {
        sh "ssh ${DEPLOY_HOST} 'mkdir -p ${DEPLOY_DIR}'"
        sh "printf '%s' \"${DATABASE_URL}\""
      }
    }
  }
}
"""
        program = import_jenkins.parse_jenkinsfile(jenkinsfile)
        result = import_jenkins.translate_program(program, "deploy", None, None, None)
        steps = result.job["pipeline"]["stages"][0]["steps"]
        self.assertEqual(steps[0]["sh"], "ssh grimlock@web1 'mkdir -p /srv/app'")
        self.assertIn("${DATABASE_URL}", steps[1]["sh"])
        self.assertEqual(
            result.job["pipeline"]["credentials"]["DATABASE_URL"],
            "database-url-app",
        )


if __name__ == "__main__":
    unittest.main()
