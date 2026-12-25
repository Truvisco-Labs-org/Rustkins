# Rustkins

## Goal

Rustkins is a small, self-hosted continuous integration (CI) server written in Rust. It gives home labs and small teams a Jenkins-like system for running pipeline jobs, building branches, and storing artifacts without the size and setup cost of a full Jenkins install. It runs as one binary with local file storage, a built-in web interface, a REST API, and optional authentication.

## Existing Features

- **Pipeline jobs from JSON or YAML.** Jobs define ordered stages and steps with shell commands (`sh`) or Git checkout. Pipelines support `env`, stored secrets, `retries` up to 10, `when` conditions, `parallel` stage groups, `post` success/failure/always steps, step timeouts, per-step `dir`, per-step env, stage `matrix`, and Jenkins-compatible variables.

- **Build triggers and parameters.** Users trigger builds from the web UI, REST API, or a Git webhook protected by a shared secret. A trigger can override the branch or commit and pass typed parameters with defaults, required flags, and descriptions exposed as environment variables.

- **Build queue and executors.** A first-in-first-out queue runs builds in a configurable number of executor slots. Jobs can set `max_concurrent` to limit parallel builds. Users can stop queued or running builds.

- **Web interface.** The UI includes a dashboard with job search, status balls, weather icons, last success/failure and duration, a New Item page, job overview and configure pages, build pages, live console output that refreshes every 2 seconds, a build queue page, a Manage page, and login/logout. Form posts reject cross-site requests.

- **Artifacts, logs, and retention.** Pipeline `artifacts` paths and globs are archived after a build, with list and download endpoints and build-page links. Console logs are written during the run, stop at a size limit with a truncation marker, and are offered as plain text or line-numbered JSON. Each job keeps its newest configured number of finished builds.

- **Secrets and credentials.** Pipeline secrets, API tokens, and credentials (`secret-text`, `secret-file`, `username-password`, `ssh-private-key`) are stored on disk with restricted permissions. Steps bind credentials explicitly, can mark bindings optional, and can use dynamic ids from parameters or env values. `credential scan` reports which ids jobs need and whether they are stored.

- **Authentication and access control.** Optional API tokens have `read` or `write` roles and are stored as hashes. Browser sessions use HttpOnly cookies, last 4 hours, and survive server restarts until they expire. Optional Google OAuth sign-in is restricted to one verified email. Non-local addresses are refused when no auth is configured unless explicitly allowed.

- **Persistence and restart recovery.** Jobs, builds, logs, artifacts, tokens, secrets, and credentials live in the data directory. Running builds are marked failed after a controller restart or shutdown; queued builds resume after restart.

- **Operations endpoints and packaging.** The server exposes `/healthz`, `/api/version`, `/metrics` in Prometheus format, and `/api/queue`. It reads a JSON config file and CLI flags. The repo includes a non-root Dockerfile, a systemd unit, launchd plist, nginx virtual-host examples, a zenbook container setup with binary hot reload (`scripts/build_binary.sh`, `packaging/zenbook-container.sh`), and Jenkinsfile import and refresh scripts (`scripts/import_jenkins.py`, `scripts/refresh_jobs.py`).

- **Automated tests.** Unit tests cover pipeline validation, conditions, secrets, queues, storage, and config. Integration tests start a real server and test the API, UI, auth, OAuth with a mock provider, Git, artifacts, and operations. Cucumber BDD tests cover job management, pipeline execution, and the build queue.

## Next Steps

- **Build notifications.** Add per-job notification targets for email, Slack, Discord, and generic webhooks on success, failure, and recovery. Notifications are the missing piece that lets users trust unattended builds.

- **Signed GitHub and GitLab integration.** Replace or extend the shared-secret webhook with provider signature checks, push and pull-request events, and commit status reporting back to the provider. This removes manual webhook setup and shows build results where developers review code.

- **Scheduled and polling triggers.** Add cron-style schedules, polling of Git branches, and manual approval gates. Teams can then run nightly builds, releases, and deploy steps without external cron jobs.

- **Multi-user accounts with per-job permissions.** Add named users, teams, and scoped roles instead of a single Google account or shared tokens, plus an audit log of job edits, triggers, and secret changes. This is needed before several people share one controller.

- **Isolated container executors.** Support Docker or Podman agents per build, cached dependency volumes, and resource limits. Container isolation protects the host and gives repeatable builds.

- **Test reports and pipeline graph.** Parse JUnit XML and coverage reports, show test failure details and flaky test history, and render a pipeline stage graph with timings. Users can diagnose failures without reading raw logs.

- **Downstream jobs and deploy workflow.** Let jobs trigger downstream jobs and pass artifacts or parameters, with environment promotion and rollback views. This turns Rustkins from a build runner into a small delivery pipeline.

- **Pipeline templates and sharing.** Add reusable pipeline snippets, job export/import bundles, and a template gallery for common stacks such as Go, Node, Rust, and Docker. Templates cut setup time for new users and encourage adoption.
