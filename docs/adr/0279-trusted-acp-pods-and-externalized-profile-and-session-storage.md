---
status: proposed
---

# 0279. Trusted ACP Pods and externalized profile and session storage

Decided on 2026-12-26. Amends [ADR 0187](0187-aidash-agents-call-external-harnesses-over-acp.md), [ADR 0193](deprecated/0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md), [ADR 0236](0236-isolate-runner-cargo-workspace-and-retain-python-execution-boundary.md), and [ADR 0252](deprecated/0252-external-agent-seats-run-directly-over-acp-with-profile-scoped-holds.md). Amended by [ADR 0295](0295-rebuild-run-environments-from-scratch-checkpoints.md): prompt turns now run inside the Run's shared Execution Pod with trusted `aidash-acp control` outside the guest chroot, zero OAuth tokens in `/profile`, no `snapshot_harnesses`, and Worker-driven Scratch checkpoints for `/work`; separate short-lived auth Pods remain only for Claude Code sign-in and OAuth token renewal and upload typed credentials instead of HOME archives.

## Context

[ADR 0187](0187-aidash-agents-call-external-harnesses-over-acp.md) and [ADR 0252](deprecated/0252-external-agent-seats-run-directly-over-acp-with-profile-scoped-holds.md) treated each External Agent ACP Pod as a zero-trust, zero-API sandbox: the Runner drove `aidash-acp` over long-lived `kubectl exec` standard-I/O streams, mounted a `ReadWriteOncePod` master `PersistentVolumeClaim` at `/profile` (mixing OAuth credentials with local session state and serializing jobs on that volume), and planned CSI `VolumeSnapshot` clones or dedicated snapshotter Pods to unlock concurrency. Long-lived `kubectl exec` streams coupled turn completion to Kubernetes API server WebSocket stability, and `ReadWriteOncePod` claims kept stateful volumes inside the sandbox namespace.

Because Aidash builds and pins `aidash-acp` and the bundled vendor ACP adapters from reviewed images, we treat `aidash-acp` as a trusted Aidash helper process while retaining gVisor runtime isolation and Run-scoped credentials to contain untrusted prompt-driven commands.

## Decisions

1. **Trusted `aidash-acp` process inside a gVisor-isolated, Run-scoped Pod.**
   - Every ACP Pod continues running under the pinned **gVisor (`runsc`)** `RuntimeClass` with `automountServiceAccountToken: false` and restricted `NetworkPolicy` so prompt injection or untrusted repository scripts inside the external harness cannot escape the container or reach cluster internals, other Tenants' data, or PostgreSQL.
   - Instead of Deployment-wide database or bucket credentials, each ACP Pod receives a short-lived, single-Operation bearer token (via Projected Volume or Pod specification) and short-lived pre-signed URLs (or Operation-scoped staging endpoints) restricted to that Run's authorized inputs, session archive, profile bundle, and output prefix.
2. **Replace `kubectl exec` control streaming with direct internal API communication.**
   - The Runner's role for External Agent jobs narrows to creating, watching, force-stopping, and recording billing finalizer receipts for ACP Pods ([ADR 0278](0278-ephemeral-task-layer-volumes-and-externalized-runner-journal.md)). The Runner no longer drives ACP turns or sign-in loopback relays over `kubectl exec`.
   - At startup, `aidash-acp` connects directly over HTTPS or mTLS to Aidash's internal ACP control endpoint (allowed by `NetworkPolicy` alongside the approved vendor CONNECT proxy and Egress Gateway) using its single-Operation token. Through this typed HTTP streaming channel, `aidash-acp` fetches the admitted job manifest, streams captured ACP history events durably to the server, awaits bidirectional `session/request_permission` approvals and sign-in loopback callbacks, and commits final turn outcomes and output digests. Local development uses the exact same HTTP contract.
3. **Eliminate `ReadWriteOncePod` PVCs and separate credentials, ACP sessions, and workspaces onto `emptyDir` plus external stores.**
   - ACP Pods mount no `PersistentVolumeClaim`, CSI `VolumeSnapshot` clone, or snapshotter-copied volume. Every ACP Pod mounts four bounded Pod-local `emptyDir` directories: `/profile`, `/session`, `/work`, and `/tmp`.
   - **Master OAuth credentials (`External Agent Profile`).** Owned by `(AcpProfileKey, credential_generation)`. Sign-in jobs seal the resulting credential files as an encrypted bundle in the Deployment's Secret Store (or server-encrypted `BlobStore` object) and never leave persistent disks in Kubernetes. Before a subscription-backed job starts, `aidash-acp` unpacks the authorized credential bundle into `/profile` (`emptyDir`). Harnesses on the verified `snapshot_harnesses` allowlist (proven safe under concurrent token use per RFC 9700 Section 4.14) run concurrently from read-only unpacked bundles. Unverified OAuth harnesses serialize profile checkout and refreshed-bundle write-back through Profile Coordinator database leases in PostgreSQL ([ADR 0252](deprecated/0252-external-agent-seats-run-directly-over-acp-with-profile-scoped-holds.md)) without Kubernetes volume locks.
   - **API-key Gateway mode.** Models such as Claude Code on Cloud and Dedicated mount an empty `/profile` `emptyDir`, send model traffic through the per-operation Egress Gateway and Tenant Secret Broker as before, and run with unrestricted Pod concurrency.
   - **ACP session state.** Owned by `(run_id, participant, attempt, session_id)` and stored separately from `/profile` as an encrypted archive in `BlobStore` (or local `LocalBlobStore` in local development). Follow-up turns (`continue_from_exchange`) unpack the prior session archive into `/session` (`emptyDir`) at Pod start and upload the updated session archive at turn end, enabling cross-Pod session continuation without shared volumes.
   - **Workspace files (`/work`).** `aidash-acp` downloads only admitted `Run Input` and Task Layer staged files ([ADR 0252](deprecated/0252-external-agent-seats-run-directly-over-acp-with-profile-scoped-holds.md) Section 3) from `BlobStore` at start and uploads created or modified files back to `BlobStore` before reporting turn completion.

## Considered options

- **Remove gVisor and run ACP Pods as ordinary unisolated containers with direct PostgreSQL and bucket credentials.** Rejected. Trusting the `aidash-acp` binary does not make model-executed shell commands trustworthy under prompt injection. gVisor plus single-Operation API tokens prevents cross-Tenant lateral movement at minimal complexity cost.
- **Keep `kubectl exec` for control and move only `/profile` and `/session` to Object Storage.** Rejected. Direct HTTP or mTLS calls from `aidash-acp` eliminate Kubernetes API server exec-stream drops, remove Runner-side ACP history buffering, and let sign-in callback delivery and permission prompts use standard authenticated endpoints.
- **Allow concurrent unverified OAuth jobs to unpack `/profile` without database serialization.** Rejected. Concurrent refresh-token rotation on harnesses without a verified refresh test can revoke the user's master session at the vendor, forcing repeated manual sign-ins.

## Consequences

- The sandbox namespace holds zero `PersistentVolumeClaim` or `VolumeSnapshot` objects for External Agents, and `execution.runner.externalAgentJobs.storageClassName`, `csi_clone`, and `snapshotter_pod` configuration options are retired.
- Cross-Pod ACP session continuation works identically across Cloud Object Storage and local development `LocalBlobStore`, unblocking parallel `EphemeralSnapshot` execution for API-key jobs and refresh-verified OAuth harnesses.
