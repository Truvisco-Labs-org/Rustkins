# Rustkins

Rustkins is a small, self-hosted CI server written in Rust, inspired by Jenkins.
This first milestone implements the core controller slice: pipeline jobs, a build
queue with executor slots, console logs, persistent state, a REST API and a web
dashboard. The dashboard listens on port 18020 and proxies API calls to port
18021, so you can open it from another device, for example over Tailscale.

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
- Web dashboard: list, create, trigger and delete jobs, watch builds and read
  console logs from a browser.
- Built-in API proxy: the dashboard serves on port 18020, binds `0.0.0.0` by
  default (reachable by Tailscale IP or name), and forwards `/api/*` and
  `/healthz` to the API on port 18021.
- Same-origin protection: state-changing requests (POST, DELETE) whose `Origin`
  does not match `Host` (or that send `Sec-Fetch-Site: cross-site`) are
  rejected with 403.

## Quick start

```bash
cargo run -p rustkins -- serve --data-dir ./rustkins-data --executors 2
```

With the defaults:

- Web dashboard: `http://<this-machine-ip>:18020` (for example
  `http://<tailscale-ip>:18020`). It listens on `0.0.0.0:18020`.
- API: `http://127.0.0.1:18021` (local only). The dashboard proxies `/api/*`
  and `/healthz` to this port, so remote clients only need port 18020.

To change the ports or bind addresses:

```bash
cargo run -p rustkins -- serve \
  --web-host 0.0.0.0 --web-port 18020 \
  --api-host 127.0.0.1 --api-port 18021 \
  --data-dir ./rustkins-data --executors 2
```

To accept connections on Tailscale only, bind the Tailscale IP instead of all
interfaces (find it with `tailscale ip -4`):

```bash
cargo run -p rustkins -- serve --web-host 100.64.0.10 --data-dir ./rustkins-data
```

The old `--host` and `--port` flags still work as aliases for `--api-host` and
`--api-port`.

> **Security note:** Rustkins has no login yet, and jobs run shell commands as
> the server user. The default `--web-host 0.0.0.0` exposes the dashboard on
> every network interface (LAN, Wi-Fi and Tailscale). Use
> `--web-host <tailscale-ip>` or a firewall rule if the port must be reachable
> from the tailnet only. Cross-origin POST and DELETE requests from other web
> pages are rejected with 403, but that is not authentication.

Create a job from YAML:

```bash
curl -X POST "http://127.0.0.1:18021/api/jobs/yaml?name=demo" \
  -H "content-type: application/yaml" \
  --data-binary $'stages:\n  - name: Build\n    steps:\n      - sh: echo hello\n'
```

The same calls also work through the dashboard port, for example
`http://<this-machine-ip>:18020/api/jobs/demo`.

Trigger a build, check its state and read the log:

```bash
curl -X POST http://127.0.0.1:18021/api/jobs/demo/builds
curl http://127.0.0.1:18021/api/jobs/demo/builds/1
curl http://127.0.0.1:18021/api/jobs/demo/builds/1/log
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
active-build conflicts return 409, state-changing requests from another origin
return 403, and internal errors return 500.

Build states: `queued`, `running`, `success`, `failed`.

### Web frontend

The web frontend (port 18020 by default) serves the dashboard at `/`, with its
assets at `/assets/app.js`, `/assets/styles.css` and `/favicon.svg`. It forwards
the API paths to the API server:

| Method | Path | Description |
|---|---|---|
| ANY | `/api/*` | Proxied to the API server on `127.0.0.1:18021` |
| GET | `/healthz` | Proxied API health check |

If the API is not reachable, proxied requests return 502 with a JSON error.
Cross-origin `POST` and `DELETE` requests to the frontend (for example a form
post from another site) are rejected with 403 before they are proxied.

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
- **Integration tests** (`crates/rustkins/tests/api.rs`, `crates/rustkins/tests/web.rs`):
  start a real server on an ephemeral port and exercise the HTTP API, logs,
  queue order, persistence across restart, error responses, the web frontend
  assets and the API proxy.
- **BDD tests** (`crates/rustkins/tests/bdd.rs`): Cucumber scenarios from
  `crates/rustkins/tests/features/*.feature` run against a live server, including
  the web frontend and proxy.

Run one suite at a time:

```bash
cargo test -p rustkins-core --lib
cargo test -p rustkins --test api
cargo test -p rustkins --test web
cargo test -p rustkins --test bdd
```

The tests use POSIX shell commands (`sh`, `sleep`, `echo`), so run them on Linux
or macOS.

## Project layout

```text
crates/rustkins-core/   model, pipeline, store, runner, controller
crates/rustkins/        HTTP API, web frontend + proxy, CLI binary, integration + BDD tests
crates/rustkins/web/    embedded web dashboard (HTML, CSS, JS, icon)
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
