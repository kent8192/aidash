---
status: accepted
---

# 0236. Isolate the Runner Cargo workspace and retain Python for guest and document tools

Share the wire contract without making server CI build the Runner's Kubernetes and Linux dependencies. Server builds already run out of memory (#1865).

## Dependency direction

The root workspace owns `crates/aidash-runner-protocol` (#2018). Limit its dependencies to `serde`, `serde_json`, `uuid` and `thiserror`. It defines wire DTOs, observations, capability manifests and error codes. Keep unrecognized codes as `Unknown(String)`. Use JSON values for untyped payloads such as `python_result`, MCP and Browser state. Task Pod and Task Layer state machines stay in `aidash-domain` (#1731). Recovery policy, including `recovery_owner()`, stays in `aidash-application`.

`crates/aidash-runner-proof` computes the request identities, allocation digests and receipt proofs over the protocol's canonical wire (#2117). The server, `aidash-runner` and `aidash-pod-helper` share it, so signing and verification have one implementation. Limit its dependencies to `aidash-runner-protocol`, `sha2`, `hmac` and `serde_json`.

Both shared crates have standalone manifests with no `workspace = true` entries. The isolated workspaces and the Docker builds can then use them without the root `Cargo.toml`.

Give `runner/Cargo.toml` its own workspace with path dependencies on both shared crates. This follows `enterprise/`, `crates/aidash-integrations/acp/` and `enterprise/infra/gcp/observer/`. No Community manifest may reference Enterprise ([ADR 0032](0032-enterprise-is-a-separate-cargo-workspace.md)). `scripts/static_checks.py` scans every Runner member manifest and both shared ones.

## Package by privilege

- `aidash-pod-helper` runs inside the Execution Pod base ([ADR 0235](0235-ship-execution-pod-helpers-as-a-static-rust-binary.md)).
- `aidash-sandbox-tools` ships in `runner/Dockerfile` for `browser/*` and `render`. It also publishes staged package files with `overlay`. It has no host privileges.
- `aidash-node-guard` runs in the privileged control DaemonSet. It owns the guard actions, the Node cache and the gVisor installer. It calls `runsc`, `ctr` and `nsenter` through typed `Command` values and starts no interpreter.
- `aidash-runner` serves the control API and manages Kubernetes resources without the guard's host privileges.

`aidash-acp` owns the account sign-in and the job-local files of an External Agent. It shares only the manifest, path and digest contract with the Runner. The Runner journal stays out of ACP, and `runner/acp.Dockerfile` installs no `python3`.

## Control transport

The Runner reaches Kubernetes through `kube-rs`. Verify WebSocket exec with both `get` and `create` on `pods/exec`, half-close in either direction, `AttachedProcess` backpressure and watch recovery after disconnects.

Use `axum` and `hyper` with `workload_tls` mutual TLS ([ADR 0200](0200-workload-certificates.md)). Handle client disconnects consistently across routes (#1990) without abandoning accepted work.

Give every route its own path, method and typed handler. `RunnerApi` joins one trait per route family, and the request and response types come from `aidash-runner-protocol`. There is no catch-all route and no untyped `dispatch`. An unknown path answers 404, and another method on a known path answers 405. The body limit is 2 MiB unless a route sets its own `DefaultBodyLimit`. Routes that carry chunks or messages admit 6 MiB, and a base blob PATCH admits 16 MiB. The `runner-routes` static check rejects a catch-all route, an untyped `dispatch` and a second registration of one method and path.

Use `tracing` for W3C `traceparent` propagation (#1428). Export traces, logs and metrics over OTLP via `OTEL_EXPORTER_OTLP_ENDPOINT`. Keep stderr text with `trace_id`, method, path, status, ms, task, pod, generation and code on every request and refusal line.

## Where Python remains

Keep Python where the execution environment or document libraries require it. Privilege and purpose govern the boundary, with no percentage target.

- Guest `python3` runs the embedded `python_session.py` with dependencies from `requirements.in`.
- `render_office.py` uses Debian's `/usr/bin/python3` for UNO.
- `extract.py` uses `pypdf` and `openpyxl`. `documents.py` uses `python-docx` and ReportLab.

Deployment infrastructure owns shared `workload_enrol.py`. Before removing Python from `control`, provide a working runtime for enrolment and the Enterprise `activity.py` CronJob and on-demand Job. In `enterprise/infra/gcp/control/images.py`, keep Dockerfiles and privileged build contexts trusted. Only source builds such as Sandbox may use selected source contexts. The wider GCP production Python audit (#2036) and CI Python type checking (#2037) are separate.

## Contract vectors and recovery

The fixed vectors in `runner/fixtures` pin the bytes that the Rust peers exchange. They cover the request identity (excluding `proxy_credential`), HMAC receipt proofs, allocation receipts, journal records, server requests and Runner responses. The server, the Runner and the Pod helper test against the same files. A changed vector is a change of the wire contract and needs a version decision.

Verify that a restarted Rust Runner recovers its journal without losing a result, a stop obligation or an unacknowledged receipt. Exercise real cross-mount `EXDEV` on Linux.
