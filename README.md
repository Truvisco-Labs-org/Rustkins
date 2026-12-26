# Rustkins

Rustkins is a small, self-hosted CI server written in Rust.
It has pipeline jobs, a build queue with executor slots, a web UI, a REST API,
authentication, Git integration, artifacts, retention and operational tooling.

## What works today

- Web UI with a dashboard, top bar, job search, breadcrumbs,
  sidebar with Build History, status balls, build weather icons, New Item and
  Manage Rustkins pages, pipeline configuration pages, build pages and console
  output. Forms create jobs, trigger builds with parameters, stop builds,
  configure jobs and delete jobs. Active build and log pages refresh every
  2 seconds. Cross-site form posts are rejected.
- Create, read, update and delete pipeline jobs (JSON or YAML).
- Declarative pipelines with ordered stages, shell steps (`sh`) and Git
  checkout steps (`git`). Steps can retry on failure (`retries`, maximum 10)
  and run only when a `when` condition is true.
- Parallel stage groups: a stage with `parallel` runs its child stages at the
  same time.
- Post actions (`post.success`, `post.failure`, `post.always`) run after the
  main stages. A failing post step fails the build.
- Pipeline `env` values and stored secrets (`secrets` names) are injected into
  every step environment. Secrets never appear in job JSON or logs unless a
  command prints them.
- Branch and commit triggers. A branch on the trigger overrides the branch in
  each `git` step, so one job can build many branches.
- Git webhook endpoint with a shared secret, branch ref and commit support.
- Stop queued or running builds; running steps get a timeout in seconds.
- Build queue with a configurable number of executor slots (first in, first out).
  A job can set `max_concurrent` so its extra builds wait while other jobs run.
- Queue and executor state at `GET /api/queue`.
- Build parameters with required flags, defaults and descriptions. Values reach
  steps as `RUSTKINS_PARAM_<NAME>` environment variables (uppercase name).
- A fresh workspace per build. Steps get these environment variables:
  `RUSTKINS_JOB`, `RUSTKINS_BUILD_NUMBER`, `RUSTKINS_WORKSPACE`,
  `RUSTKINS_BRANCH` and `RUSTKINS_COMMIT` (the last two when set).
- Console log per build, written while the build runs and safe to read while
  non-ASCII output is being written. Output stops at `--max-log-bytes`
  (default 10 MiB) with a `[log truncated]` marker. `GET .../log?format=json`
  returns line-numbered JSON.
- Pipeline `artifacts` paths are copied from the workspace into the data
  directory after the build. List and download them with the API or the build
  page.
- Retention: each job keeps its newest `--keep-builds` finished builds (default
  20). Older records, logs, workspaces and artifacts are deleted.
- Jobs, build history, logs, artifacts and secrets are stored on disk and
  reloaded after a restart.
- Running builds are marked **failed** if the controller restarts or shuts
  down. Queued builds stay queued and run after the restart.
- Health (`/healthz`), version (`/api/version`) and Prometheus metrics
  (`/metrics`) endpoints.
- Optional API tokens with `read` and `write` roles. Browser login uses an
  HttpOnly session cookie that lasts 4 hours. API clients use
  `Authorization: Bearer <token>`.
- Optional Google OAuth browser sign-in, restricted to one verified email
  (`mauriciootta@gmail.com` by default; set `google_allowed_email` or
  `RUSTKINS_GOOGLE_ALLOWED_EMAIL` to change it).
- Non-local listen addresses are refused when no tokens and no Google OAuth
  exist, unless `--allow-anonymous` is passed.

## Web UI

The web interface has a dark top bar with logo and job search, breadcrumb strip,
main content column and a right sidebar with navigation and Build History.

- `/` is the dashboard. It lists jobs with status ball, weather icon, last
  success, last failure and last duration. Search filters jobs with `?q=...`.
  A quick create form and the New Item link are shown for write access. When a
  job has required parameters, its quick Build button becomes a "Set parameters"
  link to the job page instead.
- `/newJob` (also `/view/all/newJob`) is the New Item page. It creates a
  Pipeline job from a name, description and pipeline YAML.
- `/jobs/<name>` shows the job overview: status, tabs, Build now button,
  parameter inputs, build history, Configure link, pipeline stages and steps.
- `/jobs/<name>/configure` edits the description, optional concurrency limit
  and pipeline YAML. Build parameters stay unchanged when the form is saved.
- `/jobs/<name>/builds/<number>` shows one build, its parameters, artifacts,
  actions and status. It refreshes while the build is active.
- `/jobs/<name>/builds/<number>/log` is the Console Output page.
  It refreshes while the build is active.
- `/manage` is the Manage Rustkins page with system state, executor counts and
  links to health, metrics, queue and jobs JSON.
- `/queue` is the Build Queue page with waiting builds, running builds and
  executor status.
- `/login` and `/logout` manage the browser session cookie when auth is on.
  `/login` shows "Sign in with Google" when Google OAuth is configured.
- `/auth/google` starts Google sign-in. `/auth/google/callback` completes it.

## Ports and homelab proxy

Rustkins listens on port `18021` by default. This matches the book16 homelab
reverse proxy:

- Public `rustkins16.dev.portnumber53.com` maps to
  `rustkins.dev16.portnumber53.com`. On book16, the local `30-rustkins.conf`
  vhost sends all paths for that host to port `18021`, so the root URL serves
  the built-in Rustkins web UI and API directly. Port `18020` stays free for a
  future Vite+React frontend.
- Public `api-rustkins16.dev.portnumber53.com` maps to
  `api-rustkins.dev16.portnumber53.com` and also reaches port `18021` for API
  calls and Git webhooks. Browser requests to `/login` and `/auth/google` on
  the API host redirect to `https://rustkins16.dev.portnumber53.com` so the
  Google sign-in state cookie and callback share the root origin.

On book14, a matching `30-rustkins.conf` vhost serves
`rustkins14.dev.portnumber53.com` and `api-rustkins14.dev.portnumber53.com` on
port `18021`.

On book14, the homelab nginx container `homelab-nginx-book14` runs from
`~/.config/homelab-nginx/compose.yaml`. The user LaunchAgent
`~/Library/LaunchAgents/com.portnumber53.homelab-nginx-book14.plist` (label
`com.portnumber53.homelab-nginx-book14`) starts Docker Desktop at login, waits
for the Docker engine, and runs `docker compose up -d` to ensure the proxy
container is running, recreating it when missing. Logs go to
`~/Library/Logs/HomelabNginx/`.

This repository contains the Rust web UI and API, but no Vite+React frontend.
For Google sign-in, set
`RUSTKINS_GOOGLE_REDIRECT_URL=https://rustkins16.dev.portnumber53.com/auth/google/callback`
and add that URL as an Authorized redirect URI in Google Cloud Console. A copy
of the book16 vhost is in `packaging/30-rustkins.conf`.

## Quick start

```bash
cargo run -p rustkins -- serve --port 18021 --data-dir ./rustkins-data --executors 2 \
  --keep-builds 20 --max-log-bytes 10485760
```

Create a job from YAML:

```bash
curl -X POST "http://127.0.0.1:18021/api/jobs/yaml?name=demo" \
  -H "content-type: application/yaml" \
  --data-binary $'stages:\n  - name: Build\n    steps:\n      - sh: echo hello\n'
```

Trigger a build, check its state and read the log:

```bash
curl -X POST http://127.0.0.1:18021/api/jobs/demo/builds
curl http://127.0.0.1:18021/api/jobs/demo/builds/1
curl http://127.0.0.1:18021/api/jobs/demo/builds/1/log
curl "http://127.0.0.1:18021/api/jobs/demo/builds/1/log?format=json"
```

Update a job and export its pipeline YAML:

```bash
curl -X PUT http://127.0.0.1:18021/api/jobs/demo \
  -H "content-type: application/json" \
  -d '{"description": "new", "pipeline": {"stages": [{"name": "Build", "steps": [{"sh": "echo v2"}]}]}}'
curl http://127.0.0.1:18021/api/jobs/demo/yaml
```

## Configuration file and flags

`rustkins serve --config config.json` reads a JSON config file. Any flag given
on the command line overrides the same key in the file. Environment variables
fill Google OAuth values that are not set by the command line or config file.
Missing keys use the defaults shown here:

```json
{
  "data_dir": "./rustkins-data",
  "host": "127.0.0.1",
  "port": 18021,
  "executors": 2,
  "allow_anonymous": false,
  "keep_builds": 20,
  "max_log_bytes": 10485760,
  "google_client_id": "",
  "google_client_secret": "",
  "google_redirect_url": "",
  "google_allowed_email": ""
}
```

- Unknown keys and invalid JSON stop the process with exit code 2.
- `--executors 0`, `--keep-builds 0` and `--max-log-bytes 0` are rejected.
- `--allow-anonymous` enables anonymous access on a non-local address;
  `--allow-anonymous false` disables it even when the file sets `true`.
- Google OAuth flags are `--google-client-id`, `--google-client-secret` and
  `--google-redirect-url`. The matching environment variables are
  `RUSTKINS_GOOGLE_CLIENT_ID`, `RUSTKINS_GOOGLE_CLIENT_SECRET` and
  `RUSTKINS_GOOGLE_REDIRECT_URL`. All three values are required together.
- `--google-allowed-email` (config key `google_allowed_email`, environment
  variable `RUSTKINS_GOOGLE_ALLOWED_EMAIL`) changes the only Google account
  email allowed to sign in. Without it, `mauriciootta@gmail.com` is used.
- The redirect URL must start with `http://` or `https://` and its path must end
  with `/auth/google/callback`. It must not contain a query string or fragment.
- A copy for systemd is in `packaging/rustkins.example.json`.

## Pipeline format

```yaml
stages:
  - name: Build
    steps:
      - git:
          url: https://example.com/team/app.git
          branch: main
          depth: 1
      - sh: cargo build
      - name: unit tests
        sh: cargo test
  - name: Package
    steps:
      - sh: echo "packaged build $RUSTKINS_BUILD_NUMBER"
        timeout_secs: 300
```

- `stages` run in order. `steps` inside a stage run in order.
- Each step has either a non-empty `sh` command or a `git` checkout. Both in
  one step is rejected. Steps may have a `name` for the log.
- `git` takes a `url` and optional `branch` and `depth` (minimum 1). Git must be
  installed on the controller. The repository is cloned into the build workspace.
  Credentials in the URL are hidden in the log.
- `timeout_secs` is optional. A step that runs longer is killed and the build fails.
- `artifacts` is an optional list of safe relative paths to archive after the
  build (for example `dist` or `top.txt`). Directories are copied recursively;
  symlinks and missing paths are skipped with a log warning. Failed builds
  still archive files that exist. Cancelled builds do not archive.
- `env` values, `secrets` names, `retries`, `when`, `parallel` stages and
  `post` actions are described below.
- A trigger can pass `branch`, `commit`, `cause` and `parameters` as a JSON body:
  `{"branch": "feature/x", "commit": "abc123", "cause": "manual"}`.
  The branch overrides the branch in each `git` step. A commit checks out that
  exact commit after clone. All values are stored on the build record.
- A Git webhook can trigger a build: `POST /webhooks/git` with header
  `X-Rustkins-Secret` and JSON such as
  `{"job": "demo", "ref": "refs/heads/main", "after": "abc123"}`. `branch`,
  `commit` and `parameters` fields also work. Set the shared secret with
  `rustkins webhook-secret set --data-dir ./rustkins-data` (reads standard input).
- Steps run with `sh -c` on Unix and `cmd /C` on Windows.
- The first failing step fails the build and stops all later steps.
- Unknown fields, empty stages, duplicate stage names and empty commands are rejected.

## Build parameters

A job created from JSON can declare `parameters`:

```json
{
  "name": "deploy",
  "max_concurrent": 1,
  "pipeline": { "stages": [{ "name": "Run", "steps": [{ "sh": "echo $RUSTKINS_PARAM_TARGET" }] }] },
  "parameters": [
    { "name": "target", "required": true, "description": "Environment to deploy" },
    { "name": "dry_run", "default": "yes" }
  ]
}
```

- Trigger with `{"parameters": {"target": "prod"}}`. Unknown names and missing
  required values return 400. Defaults fill omitted optional values.
- The web job page shows one input per parameter. Webhooks can also send a
  `parameters` object.
- A job with `max_concurrent: 1` runs at most one build at a time. Its other
  builds stay queued while other jobs use free executors.
- `PUT /api/jobs/{name}` replaces `description`, `pipeline`, `max_concurrent`
  and `parameters`. The job name stays the same. Builds already queued or
  running keep the definition they captured; new builds use the updated job.
- `GET /api/jobs/{name}/yaml` returns the pipeline as YAML. It can be posted
  back to `/api/jobs/yaml?name=<new>` to create another job.

## Pipeline features

```yaml
env:
  GREETING: hello
secrets:
  - API_TOKEN
stages:
  - name: Build
    steps:
      - name: flaky check
        sh: ./check.sh
        retries: 2
      - name: deploy only on main
        sh: ./deploy.sh
        when: "branch == 'main' && param.TARGET == 'prod'"
  - name: Checks
    parallel:
      - name: Unit
        steps:
          - sh: cargo test
      - name: Lint
        steps:
          - sh: cargo clippy
post:
  success:
    - sh: echo "done $RUSTKINS_BUILD_NUMBER"
  failure:
    - sh: echo failed
  always:
    - sh: echo cleanup
```

- `retries: N` runs a failed step up to N more times (maximum 10). Cancelled
  steps do not retry. The final error message notes the number of attempts.
- `when` supports `==`, `!=`, `&&`, `||`, parentheses and quoted strings.
  Variables are `branch`, `commit`, `job`, `build_number`, `param.NAME`
  (trigger parameter), and `env.NAME` (pipeline env or secret). A bare value
  such as `param.FLAG` is true when set and not empty, `0` or `false`.
- A `parallel` stage has child stages with `steps`. Child stages run at the same
  time; nested parallel groups and stages with both `steps` and `parallel` are
  rejected. If one branch fails, other branches finish and the build fails.
- `post` steps use the same step format. `success` runs after a successful
  build, `failure` after a failed build, and `always` runs after either one.
  Cancelled builds skip post steps. A post step failure turns a successful
  build into a failed build but does not hide an earlier failure.
- `env` values and secret values are added to step environments. Names must be
  valid environment variable names and must not start with `RUSTKINS_`. A
  secret name cannot also be an `env` key, and duplicate secret names are
  rejected. A build fails before its steps run when a listed secret is missing.
- Manage secrets from the command line:
  `printf 's3cret' | rustkins secret set --data-dir ./rustkins-data --name API_TOKEN`,
  `rustkins secret list --data-dir ./rustkins-data`, and
  `rustkins secret delete --data-dir ./rustkins-data --name API_TOKEN`.
  Values live in `<data-dir>/secrets.json` (mode 600 on Unix); `list` prints
  names only.
- Credentials are stored separately in `<data-dir>/credentials.json` (mode 600
  on Unix) and are bound per step, never injected globally. Types are `secret-text`, `secret-file`,
  `username-password` and `ssh-private-key`:
  `printf 'value' | rustkins credential set --data-dir ./rustkins-data --id prod-db --type secret-text`,
  `rustkins credential list --data-dir ./rustkins-data`,
  `rustkins credential scan --data-dir ./rustkins-data`, and
  `rustkins credential delete --data-dir ./rustkins-data --id prod-db`.
  `scan` reads all jobs without changing the data directory and prints every
  required credential id with its expected type, `set`/`missing` status and the
  jobs that use it. Type names use the same underscore form as `kind` in
  `credentials.json`: `secret_text`, `secret_file`, `username_password` and
  `ssh_private_key`. Bindings can set `kind` to record the expected type from
  the source Jenkinsfile.
  Steps use `credentials: [{id, env}]`, `{id, username_env, password_env}` or
  `{id, key_file_env}` and `ssh_agent: [credential-id]`. Set `optional: true`
  on a binding to skip it when its credential id resolves to empty or the
  credential is not stored. The build log notes each skipped optional binding.
  Credential ids can be dynamic with `param.NAME` or `env.NAME`.
  `GET /api/credentials` lists ids, types and descriptions only.
- Jenkins compatibility: steps support `dir`, per-step `env`, `git` checkout,
  `when` on stages and steps, stage `matrix`, `sh` with retries/timeouts and
  Jenkins variables (`WORKSPACE`, `JOB_NAME`, `BUILD_NUMBER`, `BUILD_TAG`,
  `BRANCH_NAME`, `GIT_COMMIT`). A step can append `KEY=VALUE` lines to
  `$RUSTKINS_ENV_FILE`; following steps and stages see those variables in their
  shell environment and in `env.NAME` conditions.
- `artifacts` accepts relative paths and globs (`*`, `?`, `**`) such as
  `backend/bin/facebook-import-*`. Archived artifact downloads reject globs.
- `scripts/import_jenkins.py translate` converts a Jenkinsfile into a job JSON;
  `scripts/import_jenkins.py import-all` reads Jenkins job metadata and
  Jenkinsfiles and writes job definitions. Jobs 7 (Averto), 32 (Homelab) and
  35 (MauricioOtta) have job-specific translations; job 48 has a brace repair.
- `scripts/refresh_jobs.py` refreshes each stored job in `rustkins-data/jobs`
  from the latest Jenkinsfile on its repository branch. It reads the git URL
  and branch from the stored job, fetches the Jenkinsfile into a temporary git
  cache, applies the same job-specific translations, keeps the stored
  description and checkout credential (and fills the default credential for the
  repository host when none is stored), and writes only jobs that changed.
  Freestyle jobs imported from Jenkins XML are skipped. Use `--dry-run` to
  preview changes, or `--check` to exit non-zero when any job would change.
  `--only JOB` limits a run to named jobs. Add `--api-url
  http://127.0.0.1:18021` (and `--api-token-file` or `RUSTKINS_API_TOKEN` when
  authentication is on) to update the running server. The script exits non-zero
  when any job fails.

## HTTP API

| Method | Path | Description |
|---|---|---|
| GET | `/` | HTML home page listing jobs |
| GET | `/healthz` | Liveness check |
| GET | `/metrics` | Prometheus text metrics (`read` role or auth off) |
| GET | `/api/version` | Name and version |
| GET | `/api/jobs` | List jobs |
| GET | `/api/credentials` | List credential ids, types and descriptions (never values) |
| GET | `/api/queue` | Executor slots, running builds and queued builds |
| POST | `/api/jobs` | Create a job from JSON (`name`, optional `description`, `pipeline`, `max_concurrent`, `parameters`) |
| POST | `/api/jobs/yaml?name=<name>` | Create a job from a YAML pipeline body |
| GET | `/api/jobs/{name}` | Get a job |
| PUT | `/api/jobs/{name}` | Replace `description`, `pipeline`, `max_concurrent` and `parameters` |
| DELETE | `/api/jobs/{name}` | Delete a job and its history (409 while builds are active) |
| GET | `/api/jobs/{name}/yaml` | Pipeline as YAML |
| GET | `/api/jobs/{name}/builds` | List builds, oldest first; optional `limit` (1-500) and `offset` |
| POST | `/api/jobs/{name}/builds` | Queue a build; optional JSON `branch`, `commit`, `cause`, `parameters`; returns 201 and a `Location` header |
| GET | `/api/jobs/{name}/builds/{number}` | Get a build record |
| POST | `/api/jobs/{name}/builds/{number}/stop` | Cancel a queued or running build |
| GET | `/api/jobs/{name}/builds/{number}/log` | Console log as plain text; add `?format=json` for line objects |
| GET | `/api/jobs/{name}/builds/{number}/artifacts` | List archived artifact files with sizes |
| GET | `/api/jobs/{name}/builds/{number}/artifacts/{path}` | Download one archived artifact |
| POST | `/webhooks/git` | Trigger a job from a Git push; needs `X-Rustkins-Secret` and a `job` field |

API errors use JSON: `{"error": "..."}`. Validation and malformed-request
errors return 400 or 422, missing resources return 404, name conflicts and
active-build conflicts return 409, and internal errors return 500. Job create
and update bodies reject unknown JSON fields.

Build states: `queued`, `running`, `success`, `failed`, `cancelled`.

`GET /api/jobs/{name}/builds/{number}/log?format=json` returns:

```json
{
  "job": "demo",
  "number": 1,
  "status": "success",
  "lines": [{ "line": 1, "text": "Rustkins build #1 of 'demo'" }]
}
```

`GET /metrics` returns Prometheus text with `rustkins_jobs`,
`rustkins_executors_total`, `rustkins_executors_busy`, `rustkins_executors_idle`,
`rustkins_running_builds`, `rustkins_queued_builds` and
`rustkins_builds_total{job="...",status="..."}`.

## Authentication

Authentication is off while the data directory has no API tokens and Google
OAuth is not configured. Authentication turns on when either API tokens exist or
Google OAuth is configured.

### Google OAuth

Google sign-in is limited to one Google account: **mauriciootta@gmail.com** by
default. Set `google_allowed_email`, `--google-allowed-email` or
`RUSTKINS_GOOGLE_ALLOWED_EMAIL` to allow a different verified email, for example
`mauricio@portnumber53.com` on zenbook. The Google `email_verified` value must
be `true`. Any other account is rejected with 403 and gets no session.

1. In Google Cloud Console, create an OAuth client ID of type **Web
   application**.
2. Add an authorized redirect URI equal to your Rustkins URL followed by
   `/auth/google/callback`, for example
   `https://rustkins.example.com/auth/google/callback`. For the book16 homelab,
   use `https://rustkins16.dev.portnumber53.com/auth/google/callback`; for the
   zenbook homelab, use
   `https://rustkins70.dev.portnumber53.com/auth/google/callback`.
3. Start Rustkins with all three Google OAuth values (and optionally
   `RUSTKINS_GOOGLE_ALLOWED_EMAIL`):

```bash
RUSTKINS_GOOGLE_CLIENT_ID='...' \
RUSTKINS_GOOGLE_CLIENT_SECRET='...' \
RUSTKINS_GOOGLE_REDIRECT_URL='https://rustkins.example.com/auth/google/callback' \
RUSTKINS_GOOGLE_ALLOWED_EMAIL='mauricio@portnumber53.com' \
rustkins serve --host 127.0.0.1 --port 18021 --data-dir ./rustkins-data
```

You can also put these keys in the JSON config file or pass
`--google-client-id`, `--google-client-secret`, `--google-redirect-url` and
`--google-allowed-email`. The three OAuth values must be set together, and the
values are validated before the server starts.

- The login page shows **Sign in with Google** when OAuth is configured. The link
  goes to `/auth/google`, which sends the browser to Google.
- Google returns to `/auth/google/callback`. Rustkins checks a random `state`
  value tied to an HttpOnly cookie, exchanges the code with PKCE `S256`, checks
  the verified email, then creates a write-role browser session.
- Rustkins logs each `/auth/google` and `/auth/google/callback` request and
  its result to standard error (the service log file). Lines start with
  `rustkins: google sign-in` and include the UTC time, the route, the result
  and the failure reason. Secrets, authorization codes and state values are
  never logged.
- Browser sessions use an HttpOnly `SameSite=Lax` cookie with `Max-Age=14400`.
  The cookie has `Secure` when the configured redirect URL uses `https://`.
  Sessions last 4 hours and are saved in `<data-dir>/sessions.json`, so active
  logins survive a server restart.
- Client IDs and secrets are not written to the data directory. The client
  secret is redacted from debug output.
- A non-local listen address (for example `0.0.0.0`) is allowed without API
  tokens when Google OAuth is configured.

### API tokens

Create a token before you start the server if you also want API or CLI access:

```bash
rustkins token create --data-dir ./rustkins-data --name alice --role write
rustkins token list --data-dir ./rustkins-data
rustkins token revoke --data-dir ./rustkins-data --name alice
```

The token value is printed once. Only its SHA-256 hash is stored in
`<data-dir>/tokens.json` (mode 600 on Unix).

- `read` tokens can send `GET` requests and open web pages, including `/metrics`.
- `write` tokens can also create, update and delete jobs, trigger builds, stop
  builds and change other state.
- API clients send `Authorization: Bearer <token>`.
- Browsers open `/login`, paste a token, and get an HttpOnly `SameSite=Lax`
  session cookie that lasts 4 hours. `/logout` clears it. Sessions are saved in
  `<data-dir>/sessions.json`, so active logins survive a server restart.
- A server with auth on requires auth on every route except `/healthz`,
  `/login`, `/logout`, `/auth/google`, `/auth/google/callback` and
  `/webhooks/git`. Token revokes take effect immediately.
- A non-local listen address (for example `0.0.0.0`) is refused when no tokens
  and no Google OAuth exist. Pass `--allow-anonymous` only when you accept that
  risk.

## Deployment

Docker:

```bash
docker build -t rustkins .
docker volume create rustkins-data
# Create a write token first; then the server can bind 0.0.0.0 with auth on.
docker run --rm -v rustkins-data:/data rustkins token create --data-dir /data --name admin --role write
```

Use this run command after a token exists, with Google OAuth passed as
environment variables:

```bash
docker run --rm -p 18021:18021 -v rustkins-data:/data \
  -e RUSTKINS_GOOGLE_CLIENT_ID='...' \
  -e RUSTKINS_GOOGLE_CLIENT_SECRET='...' \
  -e RUSTKINS_GOOGLE_REDIRECT_URL='https://rustkins.example.com/auth/google/callback' \
  rustkins
```

The image runs as a non-root user `rustkins`, stores data in `/data`, exposes
port 18021 and includes Git, OpenSSH client tools, rsync, Docker CLI with the
Compose plugin, etcdctl, make, Python 3, PHP 8.2 with common extensions,
Node.js 22 with npm/npx, Go 1.25.1, gcc, curl, jq, OpenSSL and PostgreSQL
client tools (`psql` and `pg_dump`) for Jenkins-compatible pipelines. The default command is
`serve --host 0.0.0.0 --port 18021 --data-dir /data`. Without a token, Google
OAuth or `--allow-anonymous true`, the server refuses to bind `0.0.0.0`.

systemd:

```bash
sudo useradd --system --home /var/lib/rustkins --shell /usr/sbin/nologin rustkins
sudo install -m 755 target/release/rustkins /usr/local/bin/rustkins
sudo install -d -o rustkins -g rustkins /var/lib/rustkins
sudo install -d /etc/rustkins
sudo cp packaging/rustkins.example.json /etc/rustkins/config.json
sudo cp packaging/rustkins.service /etc/systemd/system/rustkins.service
# Optional: Google OAuth environment variables for systemd
sudo install -m 600 /dev/null /etc/rustkins/google.env
sudo tee /etc/rustkins/google.env >/dev/null <<'EOF'
RUSTKINS_GOOGLE_CLIENT_ID=...
RUSTKINS_GOOGLE_CLIENT_SECRET=...
RUSTKINS_GOOGLE_REDIRECT_URL=https://rustkins.example.com/auth/google/callback
EOF
sudo systemctl daemon-reload
sudo systemctl enable --now rustkins
```

The unit runs as user `rustkins`, restarts on failure, and restricts write
access to `/var/lib/rustkins`. It reads optional OAuth settings from
`/etc/rustkins/google.env`. Create tokens or secrets with
`sudo -u rustkins rustkins token create --data-dir /var/lib/rustkins ...`
before using authenticated routes.

On macOS book16, Rustkins runs as the user LaunchAgent
`~/Library/LaunchAgents/com.portnumber53.rustkins.plist` (label
`com.portnumber53.rustkins`). It starts at login, keeps the installed binary
`~/.local/bin/rustkins` running on `127.0.0.1:18021`, loads
`rustkins-data/google.env` when the file exists, and writes logs to
`~/Library/Logs/Rustkins/`. A copy of the plist is in
`packaging/com.portnumber53.rustkins.plist`. After rebuilding
`target/release/rustkins`, install it to `~/.local/bin/rustkins` and run
`launchctl kickstart -k gui/$(id -u)/com.portnumber53.rustkins` to start the
new binary. On book14, the LaunchAgent PATH puts `~/.local/bin` before
`/opt/homebrew/bin` so jobs use the working `node` and `npm` there.

On zenbook, Rustkins runs as Docker container `rustkins` with host networking
and the data directory in `~/Work/Rustkins/rustkins-data`. The container runs
`packaging/rustkins-watch-entrypoint.py` and executes
`~/.local/share/rustkins/bin/rustkins`. Build and install a new binary with
`scripts/build_binary.sh`; the running container detects the new binary
within a few seconds, stops the old server cleanly and starts the new one
without recreating the container. `packaging/zenbook-container.sh` recreates
the container with the same mounts, Google OAuth environment file and binary
hot reload. Changes to runtime tools in the `Dockerfile` still need
`docker build -t rustkins:local .` and `packaging/zenbook-container.sh`.

## Data directory

```text
<data dir>/
  jobs/<job>.json
  builds/<job>/<number>.json
  logs/<job>/<number>.log
  workspaces/<job>/<number>/
  artifacts/<job>/<number>/
  tokens.json
  secrets.json
  credentials.json
  sessions.json
  webhook_secret
```

JSON writes go to a temp file and are renamed into place. On startup, a build
left in `running` state is marked `failed` with an "interrupted by controller
restart" error and its log gets an interruption note. Builds left in `queued`
state return to the queue and run after the restart. On graceful shutdown
(Ctrl-C or SIGTERM), running step process groups are killed and running builds
are marked failed with an "interrupted by controller shutdown" error; queued
builds stay queued for the next start.

## Tests

```bash
cargo test --workspace
```

- **Unit tests** (`crates/rustkins-core/src/*.rs`, `crates/rustkins/src/main.rs`):
  pipeline validation, conditions, secrets, model rules, store, runner,
  controller, queue order, restart recovery and config resolution.
- **Integration tests** (`crates/rustkins/tests/`): start a real server on an
  ephemeral port and exercise the API, UI, auth, Google OAuth with a mock
  provider, Git, artifacts, queue, pipeline features and operations routes.
  `tests/ops.rs` also checks CLI error exits.
- **BDD tests** (`crates/rustkins/tests/bdd.rs`): Cucumber scenarios from
  `crates/rustkins/tests/features/*.feature` run against a live server.
- **Script tests** (`scripts/test_*.py`): `python3 -m unittest
  scripts/test_hot_reload.py scripts/test_import_jenkins.py
  scripts/test_refresh_jobs.py` covers the hot-reload entrypoint and the
  Jenkinsfile import and refresh scripts.

The shell tests use POSIX commands, so run the full suite on Linux or macOS.
The runner has a `cfg(windows)` test for `cmd /C`; it compiles and runs only on
Windows.

## Project layout

```text
crates/rustkins-core/   model, pipeline, condition, secrets, store, runner, controller
crates/rustkins/        HTTP API, web UI, CLI server binary, integration + BDD tests
packaging/              example config, systemd unit, launchd plist, nginx vhost,
                        zenbook container script and hot-reload entrypoint
scripts/                Jenkinsfile import and refresh scripts, binary build script
Dockerfile              multi-stage container image
```

## License

MIT
