# HiveMind Getting Started

## Prerequisites

- Docker Desktop (or Docker Engine) with the `docker compose` command
- Windows PowerShell 5.1 or PowerShell 7 for the release smoke harness
- OpenSSL with Ed25519 support for generating worker execution keys
- Node.js 20.9+ for Next.js frontend builds and Playwright browser QA
- Rust stable when building or testing the backend outside Docker

Raw Compose uses the following default browser-facing URLs. The smoke harness
can assign different host ports; use the URLs it prints rather than assuming
these defaults apply to a smoke run:

| Surface or API | Default URL | Operator purpose |
| --- | --- | --- |
| Official Site | `http://localhost:8080` | Public product site and account center |
| Master UI | `http://localhost:3000` | Submit managed-function tasks and inspect their status, logs, results, and artifacts |
| Worker UI | `http://localhost:3001` | Inspect the local worker and register its capacity |
| Master API | `http://localhost:8082` | Authenticated task gateway used by Master UI; not the Official Site BFF |
| Worker control | `http://localhost:18080` | Local worker profile/control API used by Worker UI |

## Configure

Raw `docker compose` requires the following release values:

- `POSTGRES_PASSWORD`: a strong database password.
- `JWT_SECRET`: a unique, non-default application signing secret.
- `WORKER_EXECUTION_PRIVATE_KEY_PEM`: an Ed25519 private key used by nodepool
  to sign worker execution tokens.
- `WORKER_EXECUTION_PUBLIC_KEY_PEM`: the public key matching that private key;
  the worker uses it to verify execution tokens.
- `HIVEMIND_WORKER_STATE_ROOT`: optional override for an absolute, persistent
  directory holding stop-fence and other Worker state. Standalone non-Windows
  Workers default to `$XDG_STATE_HOME/hivemind/worker` or
  `$HOME/.local/state/hivemind/worker`; Docker Compose mounts a dedicated named
  volume at `/var/lib/hivemind/worker-state`. Windows defaults to
  `%LOCALAPPDATA%\Hivemind\Worker` when this variable is absent.
- `WORKER_NODEPOOL_TOKEN`: optional. Leave it blank when the Worker signs in
  through Website API and registers through Worker UI.

Start from `.env.example` for an operator deployment; ordinary downloaded clients
use their package-specific configuration. When starting services, the
`hivemind-bin` CLI searches the working directory and its parents for `.env`.
Standalone Windows Master/Worker
packages load only the file beside the executable. Configuration comes from the
process environment or `HIVEMIND_CONFIG` JSON.

Inside the Official Site Compose container, set
`WEBSITE_NODEPOOL_GRPC_ADDR=nodepool:50051`, not the template's host-local
`localhost:50051`.

Raw Compose requires the Worker backend registry at its configured path; startup
fails if the file is missing. The smoke harness creates an empty registry for
closed DSL tests. General-compute backends require operator-pinned assets and
separate validation.

Generate a matching Ed25519 key pair with OpenSSL:

```powershell
openssl genpkey -algorithm Ed25519 -out worker-execution-private.pem
openssl pkey -in worker-execution-private.pem -pubout -out worker-execution-public.pem
```

Do not commit `.env` or private keys. In an environment file, PEM values must be
encoded in the form supported by the deployment environment (the repository
template uses one line with literal `\n` separators).

For local release verification, `scripts/release-stack-smoke.ps1` generates an
ephemeral `POSTGRES_PASSWORD`, a non-default `JWT_SECRET`, and a matching Ed25519
private/public key pair when values are absent. It preserves user-supplied values
exactly and restores the calling process environment afterward. Unset host-port
variables across the stack receive collision-free ephemeral ports; this is not
limited to `REDIS_HOST_PORT` and `POSTGRES_HOST_PORT`. Explicitly supplied ports
must be available.

**Use a disposable development environment.** Normal cleanup runs
`docker compose down -v`, deleting the project's volumes. The harness does not
force a unique Compose project; supplied volume names and the default Worker
state volume may reuse existing data. Check project and volume ownership before
running it. `-KeepRunning` leaves the stack running and skips cleanup.

## External operator topology

For the deployed platform topology, keep the Orange Pi limited to the control
plane and persistent services:

```text
Orange Pi ARM64
  Nodepool + Website API + Headscale + PostgreSQL + Redis

Local suitable host
  Master + Worker
```

Master and Worker run on separate hosts and connect to the Orange Pi Nodepool
through the Headscale overlay. Keep `HEADSCALE_API_KEY` on the control plane;
never distribute it in client packages.

For a local Windows Master or Worker to enroll automatically, its configured
Website API origin must be the HTTPS origin of the deployed Rust Website API.
Set `WEBSITE_API_BASE` (or the role-specific `MASTER_WEBSITE_API_BASE` /
`WORKER_WEBSITE_API_BASE`) only when the package/runtime default does not match
your deployment. The origin must expose the protected `POST /api/vpn/config`;
the official Next BFF does not provide that VPN route. Password login is checked by Nodepool and is never sent to the website. The downloaded Worker package exposes
`WEBSITE_API_BASE` in `.env.worker.example`; the runtime also has a baked-in
public default for deployments that intentionally use it.

The ordinary packaged Master and Worker flows do not require a user-provided
`JWT_SECRET` or a manually fixed Nodepool IP. After the local Master or Worker
starts, its local UI/control surface is available without a VPN key. On the first
authenticated login, the local process forwards the bearer JWT to the Website
API, consumes the returned one-time Headscale key in memory, joins Headscale,
and waits for the Nodepool gRPC protocol probe. Only then do Master operations
or Worker registration proceed. The browser and client package never receive
`HEADSCALE_API_KEY`, and no password or reusable Headscale key is persisted.

On restart, the process first attempts to rehydrate its persisted libtailscale
state. A restored valid UI session can request a fresh one-time key if that state
was revoked or expired. An expired JWT returns to explicit login rather than
falling back to stored credentials. For unattended operator startup, an optional
role-scoped `MASTER_VPN_AUTHKEY` or `WORKER_VPN_AUTHKEY` remains supported; set
`HEADSCALE_LOGIN_SERVER` and `NODEPOOL_GRPC_ENDPOINT` as needed. Keyed startup waits for the Nodepool gRPC transport handshake and fails closed if the overlay
path is unavailable. Set `VPN_STARTUP_TIMEOUT_SECS` between 1 and 300 seconds
when the default 120-second readiness deadline needs adjustment. A login-server-only setting does not auto-enroll.

Signed client updates support verification, activation, and rollback. A production
channel additionally requires approved signed metadata and packages, plus
clean-host testing. Missing or invalid assets fail closed.

Root Compose and `infra/docker-compose.vpn.yml` are local/legacy development
configurations. Test the deployed Headscale path separately.

```bash
cd hivemind-rs
cargo build --release
```

```bash
cd frontend
npm install
npm run build

cd master-ui
npm install
npm run build

cd ../worker-ui
npm install
npm run build
```

If you prefer repository-level commands, the root `Makefile` also provides:

```bash
make build-frontend
```

This builds all three release surfaces:

- `frontend/` - official site
- `frontend/master-ui/` - customer dashboard
- `frontend/worker-ui/` - worker console

## Run

### Release smoke and browser tests

From the repository root on a disposable Windows host, run the harness to
validate packaging, build the stack, check HTTP/service health, and leave it
running for browser tests. Account flows, quorum, and settlement are tested
separately:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/release-stack-smoke.ps1 -KeepRunning
```

The harness prints every generated setting without printing secret values. Omit
`-KeepRunning` when only an automated build/start/health/cleanup smoke is needed.
Use `-CheckOnly` to validate Compose packaging and environment generation
without starting containers.

In a second PowerShell session, set `HIVEMIND_SITE_URL`, `HIVEMIND_MASTER_UI_URL`,
and `HIVEMIND_WORKER_UI_URL` to the printed URLs. Generated ports are not inherited
by that shell. The root Compose stack contains one Worker; task execution and
settlement tests under the default enforce policy need three eligible Workers. With
`MANAGED_CONSENSUS_INITIAL_REPLICAS=2`, two are dispatched first and a third is
added only when the first two disagree or time out.

Run the browser tests:

```powershell
cd frontend
npm ci
npm run test:e2e
```

To place screenshots, traces, the action transcript, downloads, and JSON results
in a specific evidence directory:

```powershell
$env:HIVEMIND_E2E_EVIDENCE_DIR = "D:\release-evidence\hivemind"
cd frontend; npm run test:e2e
```

The default evidence directory is
`.omo/evidence/task-8-release-grade-frontends-app-and-site/`. Override the
browser URLs with `HIVEMIND_SITE_URL`, `HIVEMIND_MASTER_UI_URL`, and
`HIVEMIND_WORKER_UI_URL` when verifying a deployed candidate.

After verification, return to the repository root:

```powershell
docker compose down
```

Supply a persistent `.env` before using `-KeepRunning` when possible. If the
smoke harness generated all required values and then restored the environment,
raw Compose can require placeholder values for its configuration parser during
`docker compose down`; the values do not alter the already-created project's
identity.

### Development and manual runtime

The repository root `README.md` documents the other development and runtime
entry points.

```bash
make dev
```

This is a legacy convenience target, not a self-contained quickstart: it needs
GNU Make and the legacy `docker-compose` executable, does not generate secrets
or execution keys, does not build/start frontend applications, and uses a fixed
wait instead of a database readiness check. Review its implementation and supply
the required configuration before running it.

For a manual run, configure the selected role and start `hivemind-bin` in the
mode you need (`all`, `master`, `nodepool`, `website`, or `worker`). Nodepool needs
the platform JWT secret and execution signing private key; Website API needs its
server-side account/VPN configuration; Worker needs the matching public key.
Do not distribute platform JWT secrets or database credentials to downloaded
Master/Worker clients. `all` is local composition, not a substitute for the
separate official/user-deployed topology.

To run the full local release stack, including the official site and both app
surfaces without the smoke harness, first supply the required secrets and key
pair described above:

```bash
docker compose up --build
```

The default local ports are:

- `http://localhost:8080` - official site
- `http://localhost:3000` - master UI
- `http://localhost:3001` - worker UI
- `http://localhost:8082` - master API
- `http://localhost:18080` - worker control API

## Verify

```bash
curl http://localhost:8082/health
```

For frontend release verification (with the actual running endpoints configured):

```powershell
$env:WEBSITE_NODEPOOL_GRPC_ADDR = "127.0.0.1:50051"
$env:VITE_API_BASE = "http://127.0.0.1:8082"
$env:VITE_WORKER_CONTROL_BASE = "http://127.0.0.1:18080"
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/release-frontend-smoke.ps1
```

## Trust Boundary

Nodepool is the only trusted authority for accounts, balances, task state,
worker registration, scheduling, and billing. The Official Site is only a
public product site and account center; task operations belong in Master UI and
worker operations belong in Worker UI. Browser code must not connect directly
to nodepool. The Official Site backend reaches nodepool server-side through
`WEBSITE_NODEPOOL_GRPC_ADDR`, while browser-facing traffic uses the Master API
or the local Worker control API.

The same rule governs billing for managed tasks. With
`MANAGED_CONSENSUS_ROLLOUT_MODE=enforce` (the default), Nodepool dispatches
`hcode` tasks to distinct Workers and requires a
strict-majority quorum certificate for completion. Settlement uses only validated, assignment-bound
per-replica usage evidence, including valid divergent replica results, within the
task-wide `max_cpt` cap; missing or invalid receipts are not billable. A task that
ends without a certificate is not charged under the current billing identity
(`hcode-billing-v3-failed-no-charge`). `observe` remains non-settling. A certificate proves agreement, not semantic correctness
or actual usage, and a colluding or commonly faulty Worker majority can still
agree on a wrong result.

## Troubleshooting

- **`OpenSSL is required`**: install OpenSSL and ensure `openssl` is on `PATH`,
  or supply a matching `WORKER_EXECUTION_PRIVATE_KEY_PEM` and
  `WORKER_EXECUTION_PUBLIC_KEY_PEM`.
- **Compose reports a missing variable**: raw Compose does not generate
  secrets. Fill `POSTGRES_PASSWORD`, `JWT_SECRET`, and both worker execution key
  variables, or use the release smoke harness.
- **A frontend or API port is already allocated**: raw Compose uses the defaults
  above unless overridden. Smoke assigns collision-free ephemeral ports to unset
  host-port variables across the stack. Check the printed URLs; an explicitly
  configured port is preserved and must be free.
- **An endpoint times out**: run `docker compose ps` and
  `docker compose logs <service>`; the smoke harness treats any missing surface
  or unexpected health payload as a failure.
- **Worker registration fails**: confirm
  `http://localhost:18080/api/worker-info` responds, the public key matches the
  nodepool private key, and login credentials are valid. A blank
  `WORKER_NODEPOOL_TOKEN` is expected for UI-driven registration.
- **Managed tasks do not produce a successful result**: check admission,
  readiness, runtime identity, per-replica budgets, and the round deadline
  (`MANAGED_CONSENSUS_TIMEOUT_SECS`). The default needs three eligible Workers
  from distinct owners and two matching results. With
  `MANAGED_CONSENSUS_INITIAL_REPLICAS=2`, two Workers are dispatched first and a
  third is added only when the first two disagree or time out. One root Compose
  Worker is insufficient. A single account can run the pool only with
  `MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS=false`, which is for local smoke and
  E2E runs. New v1
  automatic paid retries are disabled. Outstanding replicas must be stopped or
  fenced; unconfirmed stops retain durable slot reservations. Valid attempt-bound
  usage can still be billed for failed or no-quorum tasks.
- **Playwright cannot launch a browser**: install Edge/Chrome on Windows or the
  Playwright browser dependencies on other platforms; optionally set
  `HIVEMIND_PLAYWRIGHT_CHANNEL`.
- **A browser test fails**: inspect the configured evidence directory for the
  Playwright trace, screenshot/video, JSON report, and
  `release-flow-actions.txt` before rerunning.

## Next Steps

- Read `docs/ARCHITECTURE.md` for the current workspace layout
- Use `make test` for the main Rust workspace test pass
- Use `make build-frontend` to build all three frontend surfaces
