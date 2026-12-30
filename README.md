# Aidash

Aidash lets several Agents work on one [Shared Task](docs/features/shared-tasks.md).
Your request sets the Goal. Three participants start by default. You can
choose a different number, including one. Each Agent chooses work and
shares results. An independent [Goal Judge](docs/features/goals.md)
checks the whole Goal against the submitted answer and exact file versions.

## Start a Task

1. Sign in through OIDC or SSO. Your first sign-in creates a Personal
   [Workspace](docs/features/workspaces.md). For collaboration, create a
   Shared Workspace or accept an invitation. Every Member can read all past
   Tasks and Artifacts. Both the Owner and the invitee must acknowledge
   that history before the invitation takes effect.
2. Use a model available in that Workspace. Only the Owner manages
   Connections, credentials, and membership. A ChatGPT Plan Connection
   works only in its owner's Personal Workspace.
3. Describe the outcome and supply any input files. Work starts immediately.
   Only the Requester can agree to a substantive Goal revision.
4. Follow the Board. It shows selected Messages with the current Work
   Claims and published Artifacts. Replies and unread markers refer to
   the same Messages in both views.

For example, two Runs can investigate OCR methods at the same time. To
reserve a page, one Run takes an exclusive Work Claim for that page and
input version. The lease lasts five minutes. Each renewal needs new,
observable progress. The claim ends at most 30 minutes after the initial
grant, even after a restart. A waiting peer has priority at expiry.

Each Run has [private Scratch Space](docs/features/scratch-spaces.md).
Publish completed pages as immutable Artifact versions so another Run
can continue at the first unpublished page. Only the same Run can restore
its checkpoint. Publishing a later draft leaves a submitted version intact.
A person can answer a question or revise the Goal. Accepting part of the
result cannot complete the Task.

## Share data and track spending

- [Workspace Memory](docs/features/workspaces.md#memory-and-dreaming)
  treats every note as a suggestion. Agents call `memory_lookup` explicitly.
  Each lookup rechecks access and withdrawal. Startup and recovery inject no
  notes or index summaries. Dreaming organizes notes after a Task ends.
  It defaults to on for Personal Workspaces and requires Owner opt-in for
  Shared Workspaces.
- A [Connection](docs/features/connections-and-plugins.md) limits accounts,
  destinations, and operations. For a change, disclosure, or uncertain
  effect, consent binds the exact call. Runs share one External Operation
  record per intended action. A lost response keeps the outcome unknown
  until reconciled. A report of non-delivery cannot authorize a resend.
- A [Plugin](docs/features/connections-and-plugins.md) can come from the
  Marketplace, GitHub, or a pinned Artifact ID and version. Test the version
  in isolation, including all required Skills and MCP tools. A person must
  save and enable it before other Runs can use it.
- A [Duty](docs/features/duties.md) records each event once. It can resume
  an explicit wait or start an ordinary Task after a model-free filter.
  If the Requester leaves, the Duty stops until someone takes it over.
- [Spending](docs/features/budgets.md) covers each model call across Runs,
  replacements, judgment, and Dreaming. Aidash settles the reported cost and
  tokens once against the original attempt. It sets no spending cap. Set any
  limit in your provider account.

## Run locally

Start with an empty PostgreSQL database named `aidash_workspace` and
separate storage. The migration command, server, and Worker refuse an
incompatible schema history. Leave existing installations and files intact.

For [database setup](docs/operations/database.md), use `aidash_owner` for
migrations and separate `aidash_server` and `aidash_worker` logins for
runtime access. Both logins require `NOBYPASSRLS`. PostgreSQL forces row
level security on every Workspace-owned table. Each transaction binds its
authorized Workspace. Missing or invalid scope grants no access.

### Docker Compose

Install cargo-make and Docker Compose v2.24 or later. Start the development
services in a fresh project with `cargo make dev`. The dashboard listens on
<http://127.0.0.1:5173> and the backend on <http://127.0.0.1:18080>.
Use `docker compose --profile dev logs -f` to follow logs. Run
`cargo make dev-down` to stop services and keep the volumes.

Compose stores the credential encryption and fingerprint keys in the
`provider-credentials` volume. Keep the keys with the database. The local
[execution profile](docs/operations/core-capabilities.md) supports file
operations. Shell and Python require a separate isolated Runner.

### Sign in

Expose the dashboard, `/api`, and `/auth` through one trusted HTTPS origin.
Set `AIDASH_OIDC_PUBLIC_ORIGIN`, `AIDASH_OIDC_CLIENT_ID`, and
`AIDASH_OIDC_CLIENT_SECRET` on the backend. Register the matching
`<origin>/auth/oidc/callback` with the issuer. Set `AIDASH_OIDC_ISSUER`
when using an issuer other than Google. Keep the client secret on the server.
Identity follows the issuer and subject. Matching email addresses across
issuers do not establish the same identity.

For a local development issuer, add this configuration to `.env` and run
`cargo make dev` again. This issuer accepts any subject you enter. Keep it
off public networks.

```dotenv
COMPOSE_FILE=compose.yaml:deploy/local-oidc/compose.yaml
AIDASH_OIDC_PUBLIC_ORIGIN=https://dashboard.example.test
```

### Kubernetes

The [Worker pool](docs/operations/worker-activation.md) requires KEDA.
The always-on server reads PostgreSQL and exposes
`GET /api/scaling/worker-demand` to KEDA. A single `ScaledObject` scales
the Worker Deployment to zero when idle. Ready work, a due Duty, a released
wait, an expired execution lease, or pending delivery can wake the pool.
A human wait holds no Slot. Pod loss preserves the Run identity and
outstanding charges.

Install KEDA in the `aidash-local` kind cluster before running
`cargo make k8s-up`. Local commands use `private/local-k8s/kubeconfig`.
Run `cargo make k8s-status` to inspect Pods and Services. Check the
[activation and recovery procedure](docs/operations/worker-activation-verification.md)
before admitting work. Running `cargo make k8s-down` deletes the dedicated
cluster and its persistent data.

## Cargo workspace

Use Rust 2024 and install `protoc` on `PATH` for native builds. With the
[database roles](docs/operations/database.md) and settings configured,
run each command under its corresponding login. Run the server and Worker
in separate processes.

```sh
cargo run --locked -p aidash-server --bin aidash -- migrate
cargo run --locked -p aidash-server --bin aidash -- server
cargo run --locked -p aidash-server --bin aidash -- worker
```

| Package               | Responsibility                                                           |
| --------------------- | ------------------------------------------------------------------------ |
| `aidash-domain`       | Business models, typed state, and pure invariants.                       |
| `aidash-application`  | Authorized use cases, shared execution contracts, and external ports.    |
| `aidash-harness`      | Agent steps, worker activation, leases, cancellation, and recovery.      |
| `aidash-runtime`      | Background supervision, shutdown, and worker drain.                      |
| `aidash-integrations` | Inference, HTTP/MCP, NATS and Kubernetes adapters.                       |
| `aidash-server`       | Reinhardt HTTP/ORM/settings, app repositories/migrations, and bootstrap. |

The server assembles the adapters. The domain, application, and
execution code use ports for infrastructure access. CI checks the crate
boundaries in [AGENTS.md](AGENTS.md).

### Community and Enterprise builds

The packages above form the **Community build**, which runs only the
`self-hosted` Offering. `enterprise/` is a separate Cargo workspace with its own
`Cargo.lock`. It composes `aidash-server` into the **Enterprise build**, which
runs only the `cloud` and `dedicated` Offerings. Each Deployment selects its
Offering in `[deployment] offering` of its settings, and `self-hosted` is the
default. A build refuses to start with an Offering it does not run.

```sh
cargo test --locked --manifest-path enterprise/Cargo.toml
cargo run --locked --manifest-path enterprise/Cargo.toml --bin aidash -- serve
```

The Enterprise server needs `offering = "cloud"` in `server/settings/local.toml`.
See [Community and Enterprise builds](docs/operations/community-and-enterprise-builds.md)
for the layout, the alignment and export checks, and the images.

The [authentication service](enterprise/auth/README.md) and
[Marketplace](enterprise/marketplace/README.md) each have their own
schema, credentials, and migrations. See the
[standalone Compose profiles](enterprise/deploy/local/README.md).

### Generated API client

After changing a route or schema, run `scripts/generate-api.sh`. It exports
OpenAPI and runs Orval to update `web/src/generated/`. The dashboard
regenerates the client before development and production builds. Edit the
route or schema at its source.

## Verification

Run the structural checks without a build or database.

```sh
python3 -m unittest scripts/test_static_checks.py scripts/test_ci_scope.py scripts/test_ci_success_aggregate.py
python3 scripts/static_checks.py all --jobs 4
```

Run `scripts/check.sh` for the local suite. For one Rust partition, use
`scripts/test-rust.sh --partition identity`. Inspect partition assignments
with `python3 scripts/rust-test-partitions.py --check`. PostgreSQL integration
tests use the image built by `scripts/build-test-postgres.sh`.

The [CI and coverage guide](docs/operations/ci-coverage.md) explains how
CI selects jobs and aggregates their results. For release acceptance, use
the [Plugin benchmark](docs/evaluation/plugin-benchmark.md) and read back
the delivered Plugin. Check delivery, cost, recovery, and scale separately
from output quality.

## Desktop client

The [Tauri 2 desktop client](desktop/README.md) bundles the shared dashboard and connects to an existing local or remote Aidash server. It supports external-browser Google sign-in and persistent OS-protected credentials.

## License

Aidash is licensed by component. Original Aidash material outside `enterprise/` is Apache-2.0. Material under `enterprise/` is BUSL-1.1 with the parameters in [enterprise/LICENSE](enterprise/LICENSE). Third-party material keeps its own terms; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

The [scope notice](LICENSE) is the root statement. [docs/licensing.md](docs/licensing.md) explains the component rule, the earlier notices and the Apache-2.0 transition, [CONTRIBUTING.md](CONTRIBUTING.md) states the contribution terms, and [COMMERCIAL-LICENSING.md](COMMERCIAL-LICENSING.md) covers commercial and production use.
