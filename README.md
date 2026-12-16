# Rustkins

Rustkins is a small, self-hosted CI server written in Rust, inspired by Jenkins.
This first milestone implements the core controller slice: pipeline jobs, a build
queue with executor slots, console logs, persistent state and a REST API.

## What works today

- Create, list, get and delete pipeline jobs (JSON or YAML).
- Declarative pipelines with ordered stages and shell steps.
- Build queue with a configurable number of executor slots (first in, first out).
- A fresh workspace per build. Steps get these environment variables:
  `RUSTKINS_JOB`, `RUSTKINS_BUILD_NUMBER`, `RUSTKINS_WORKSPACE`.
- Console log per build, written while the build runs and safe to read while
  non-ASCII output is being written.
- Jobs, build history and logs are stored on disk and reloaded after a restart.
- Queued or running builds are marked **failed** if the controller restarts.
- Graceful shutdown on Ctrl-C or SIGTERM: running step process groups are killed
  and active builds are marked failed.
- Health (`/healthz`) and version (`/api/version`) endpoints.

## Quick start

```bash
cargo run -p rustkins -- serve --port 8080 --data-dir ./rustkins-data --executors 2
```

Create a job from YAML:

```bash
curl -X POST "http://127.0.0.1:8080/api/jobs/yaml?name=demo" \
  -H "content-type: application/yaml" \
  --data-binary $'stages:\n  - name: Build\n    steps:\n      - sh: echo hello\n'
```

Trigger a build, check its state and read the log:

```bash
curl -X POST http://127.0.0.1:8080/api/jobs/demo/builds
curl http://127.0.0.1:8080/api/jobs/demo/builds/1
curl http://127.0.0.1:8080/api/jobs/demo/builds/1/log
```

## Pipeline format

```yaml
stages:
  - name: Build
    steps:
      - sh: cargo build
      - name: unit tests
        sh: cargo test
  - name: Package
    steps:
      - sh: echo "packaged build $RUSTKINS_BUILD_NUMBER"
```

- `stages` run in order. `steps` inside a stage run in order.
- Each step needs a non-empty `sh` command and may have a `name` for the log.
- Steps run with `sh -c` on Unix and `cmd /C` on Windows.
- The first failing step fails the build and stops all later steps.
- Unknown fields, empty stages, duplicate stage names and empty commands are rejected.

## HTTP API

| Method | Path | Description |
|---|---|---|
| GET | `/healthz` | Liveness check |
| GET | `/api/version` | Name and version |
| GET | `/api/jobs` | List jobs |
| POST | `/api/jobs` | Create a job from JSON (`name`, optional `description`, `pipeline`) |
| POST | `/api/jobs/yaml?name=<name>` | Create a job from a YAML pipeline body |
| GET | `/api/jobs/{name}` | Get a job |
| DELETE | `/api/jobs/{name}` | Delete a job and its history (409 while builds are active) |
| GET | `/api/jobs/{name}/builds` | List builds, oldest first |
| POST | `/api/jobs/{name}/builds` | Queue a build; returns 201 and a `Location` header |
| GET | `/api/jobs/{name}/builds/{number}` | Get a build record |
| GET | `/api/jobs/{name}/builds/{number}/log` | Console log as plain text |

API errors use JSON: `{"error": "..."}`. Validation and malformed-request
errors return 400 or 422, missing resources return 404, name conflicts and
active-build conflicts return 409, and internal errors return 500.

Build states: `queued`, `running`, `success`, `failed`.

## Data directory

```text
<job data dir>/
  jobs/<job>.json
  builds/<job>/<number>.json
  logs/<job>/<number>.log
  workspaces/<job>/<number>/
```

JSON writes go to a temp file and are renamed into place. On startup, any build
left in `queued` or `running` state is marked `failed` with an "interrupted by
controller restart" error, and its log gets an interruption note. On graceful
shutdown (Ctrl-C or SIGTERM), running step process groups are killed and active
builds are marked failed with an "interrupted by controller shutdown" error.

## Tests

```bash
cargo test --workspace
```

- **Unit tests** (`crates/rustkins-core/src/*.rs`): pipeline validation and YAML
  parsing, model rules, store, step runner, controller, queue order, restart recovery.
- **Integration tests** (`crates/rustkins/tests/api.rs`): start a real server on
  an ephemeral port and exercise the HTTP API, logs, queue order, persistence
  across restart and error responses.
- **BDD tests** (`crates/rustkins/tests/bdd.rs`): Cucumber scenarios from
  `crates/rustkins/tests/features/*.feature` run against a live server.

Run one suite at a time:

```bash
cargo test -p rustkins-core --lib
cargo test -p rustkins --test api
cargo test -p rustkins --test bdd
```

The tests use POSIX shell commands (`sh`, `sleep`, `echo`), so run them on Linux
or macOS.

## Project layout

```text
crates/rustkins-core/   model, pipeline, store, runner, controller
crates/rustkins/        HTTP API, CLI server binary, integration + BDD tests
```

## Roadmap

Next milestones (see the ecosystem analysis):

1. More steps and features: named steps, artifacts, timeouts, parameters.
2. SCM: Git checkout, webhooks, multibranch jobs.
3. Agents: static Rust agent binary, mTLS, labels and executor slots.
4. Security: users, API tokens, RBAC, credentials store.
5. Plugin SDK (WASM) and Jenkinsfile / `JENKINS_HOME` import.

## License

MIT
