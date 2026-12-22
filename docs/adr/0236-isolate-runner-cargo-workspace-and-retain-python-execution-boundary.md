---
status: accepted
---

# 0236. Isolate the Runner Cargo workspace and retain Python for guest and document tools

Share the wire contract without making server CI build the Runner's Kubernetes and Linux dependencies. Server builds already run out of memory (#1865).

## Dependency direction

The root workspace owns `crates/aidash-runner-protocol` (#2018). Limit its dependencies to `serde`, `serde_json`, `uuid` and `thiserror`. It defines wire DTOs, observations, capability manifests and error codes. Keep unrecognized codes as `Unknown(String)`. Use JSON values for untyped payloads such as `python_result`, MCP and Browser state. Task Pod and Task Layer state machines stay in `aidash-domain` (#1731). Recovery policy, including `recovery_owner()`, stays in `aidash-application`.

`crates/aidash-runner-proof` computes the request identities, allocation digests and receipt proofs over the protocol's canonical wire (#2117). The server, `aidash-runner` and `aidash-pod-helper` share it, so signing and verification have one implementation. Limit its dependencies to `aidash-runner-protocol`, `sha2`, `hmac` and `serde_json`.

Both shared crates have standalone manifests with no `workspace = true` entries. The isolated workspaces and the Docker builds can then use them without the root `Cargo.toml`.

Give `runner/Cargo.toml` its own workspace with a path dependency on `../crates/aidash-runner-protocol`. This follows `enterprise/`, `crates/aidash-integrations/acp/` and `enterprise/infra/gcp/observer/`. No Community manifest may reference Enterprise ([ADR 0032](0032-enterprise-is-a-separate-cargo-workspace.md)). Extend `scripts/static_checks.py` to scan every Runner member manifest.

## Package by privilege

- `aidash-pod-helper` runs inside the Execution Pod base ([ADR 0235](0235-ship-execution-pod-helpers-as-a-static-rust-binary.md)).
- `aidash-sandbox-tools` ships in `runner/Dockerfile` for `browser/*` and `render`. Audit `install.py` and `overlay.py` for callers and required privileges. Remove unused paths and port required guest operations here without granting host privileges.
- `aidash-node-guard` runs in the privileged control DaemonSet. It owns `node_guard`, `node_cache` and `gvisor_installer`. Wrap `runsc` and `ctr` in typed `Command` calls. Replace `nsenter ... python3 -c` with a Rust subcommand that calls `setns`.
- `aidash-runner` serves the control API and manages Kubernetes resources without the guard's host privileges.

Move `account_sign_in` and job-local `external_agent_files` into the existing `aidash-acp`. Share only the manifest, path and digest contract. Keep `runner_journal` out of ACP and remove `python3` from `runner/acp.Dockerfile`.

## Control transport

Replace `kubectl` with `kube-rs`. Verify WebSocket exec with both `get` and `create` on `pods/exec`, half-close in either direction, `AttachedProcess` backpressure and watch recovery after disconnects.

Use `axum` and `hyper` with `workload_tls` mutual TLS ([ADR 0200](0200-workload-certificates.md)). Handle client disconnects consistently across routes (#1990) without abandoning accepted work. Set `DefaultBodyLimit` per route to admit 16 MiB PATCH requests and existing payloads of 6 MiB or more where required.

Use `tracing` for W3C `traceparent` propagation in place of bespoke Python handling (#1428). Export traces, logs and metrics over OTLP via `OTEL_EXPORTER_OTLP_ENDPOINT`. Keep stderr text with `trace_id`, method, path, status, ms, task, pod, generation and code on every request and refusal line.

## Python and release boundaries

Keep Python where the execution environment or document libraries require it. Privilege and purpose govern the boundary, with no percentage target.

- Guest `python3` runs the embedded `python_session.py` with dependencies from `requirements.in`.
- `render_office.py` uses Debian's `/usr/bin/python3` for UNO.
- `extract.py` uses `pypdf` and `openpyxl`. `documents.py` uses `python-docx` and ReportLab.

Deployment infrastructure owns shared `workload_enrol.py`. Before removing Python from `control`, provide a working runtime for enrolment and the Enterprise `activity.py` CronJob and on-demand Job. In `enterprise/infra/gcp/control/images.py`, keep Dockerfiles and privileged build contexts trusted. Only source builds such as Sandbox may use selected source contexts. The wider GCP production Python audit (#2036) and CI Python type checking (#2037) are separate.

Before changing the protocol or switching implementations, freeze #1730 golden fixtures. Require byte-for-byte Python and Rust JSON parity for request identity (excluding `proxy_credential`), HMAC receipt proofs and allocation receipts (`ensure_ascii=False`). Verify durable journal recovery in both directions and exercise real cross-mount `EXDEV` on Linux. #2119 removed the Python Runner, so journal recovery is now verified only across restarts of the Rust Runner.
