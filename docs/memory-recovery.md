# Built-in Memory recovery

Each logical Home has a dedicated persistent `AIDASH_MEMORY_RECOVERY_DIR`.
HTTP and worker processes for the same Home share this directory. PostgreSQL
backups must not rewind it. The initial profile requires local filesystem
locking, atomic rename and file/directory fsync; a different shared filesystem
needs its own acceptance evidence.

`epoch.cbor` anchors the Home identity and `ledger.cbor` stores its serving
gate. `units/<unit-uuid>.cbor` holds the permanent floors of the retired Memory
unit API. Nothing advances those floors any more (#1981): the ledger no longer
covers memory bodies, because Built-in Memory documents, their versions and
their revocation fences live in PostgreSQL
([ADR 0242](adr/0242-dreaming-separates-personal-node-and-tenant-scopes-and-rebuilds-documents-on-source-revocation.md)).
What remains is the epoch and the gate: a missing, corrupt, mismatched or closed
ledger makes Built-in Memory unavailable, while execution and management stay
usable.

Initialize once after the schema is created:

```sh
cargo run -p aidash-server --bin aidash -- memory-recovery init \
  --directory /absolute/persistent/home-memory-recovery
```

Compose, `cargo make k8s-up` and the GCP host installer run
`memory-recovery init-if-missing` after migrations and before starting the app.
It initializes only a Home with no ledger and no epoch anchor. It validates
existing state and preserves a closed serving gate. Partial, corrupt or
mismatched state fails deployment bootstrap and requires recovery; it never
replaces an epoch. Do not repair a missing volume by running `init` again.

Set `AIDASH_MEMORY_RECOVERY_DIR` to that same absolute path when starting the
Home HTTP server and workers.

For Helm, provision one Home-owned claim and initialize its directory with the
application UID/GID 10001. Set `memoryRecovery.existingClaim` to this claim and
`memoryRecovery.directory` to the absolute mounted directory. The chart mounts
the same claim in the server and worker. If the initialized Home is a child of
the claim root, set `memoryRecovery.subPath` to that relative directory. The
local Kubernetes initializer creates `home/`, and `cargo make k8s-up` mounts
that child at `/var/lib/aidash/memory-recovery/home` for both roles. The chart
never initializes or replaces an epoch. Run the one-time command in a separate
Job with the same image, database
credentials, Home identity and volume. A newly mounted volume root may be owned
by root: create/chown the Home directory before running `init`, rather than
depending on `fsGroup` to grant permission to chmod the volume root. Separate
Home identities must use separate claims/directories.

`memory-recovery prepare-restore` closes the persistent gate before recovery
work, and `memory-recovery status` reports the epoch and the gate. The per-bank
`backup`, `restore` and `prune` actions were removed with the Memory units they
archived.

## Ledger disk loss

The protected profile keeps the epoch in independent GCS history and rebuilds a
lost disk under supervision with `reconstruct`, `reconcile-all` and `resume`.
See [ADR 0083](adr/0083-home-recovery-ledger-loss-preserves-the-never-rewind-guarantee.md)
and the [ledger-loss recovery design](operations/home-ledger-recovery.md). Its
production acceptance is pending. The scheduled `backup-all` and `prune-remote`
Jobs have no Memory bank left to archive: they verify the ledger and report zero
banks.

## Typed recovery

A Run stopped by its semantic context reports the exact cause and the actions
the current contract authorizes. `GET /api/executions/{id}/management` returns
`semantic_recovery` next to `semantic_reason` while the Run is neither cancelled
nor finished. The view carries no content, so it stays available when the Run's
content is hidden. On the Home, each entry of
`GET /api/tasks/{task}/remote-executions` reports the same value for a remote
Run as `semantic.recovery`, also while semantic memory is disabled, and omits it
once the remote Run is cancelled or finished. A retry counts as scheduled only
while the Run is active: a paused Run is never scheduled, so it offers
`retry_unchanged_binding` instead of `wait`. While a remote Run reports a
semantic cause, the Home's remote execution controls follow these actions:
resume is offered only with `retry_unchanged_binding`, and the follow-up form
only with `create_follow_up_task`.

| Cause                                                                                                                                | Actions                                            |
| ------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------- |
| `pending`, `unavailable` or `stale` with a scheduled retry                                                                           | `wait`                                             |
| `pending`, `unavailable` or `stale` without one, `retries_exhausted`, `authority`, `configuration`, `allowance`, `provider_contract` | `retry_unchanged_binding`, `create_follow_up_task` |
| `invalidated`, `context_budget`, `durable_memory_budget`, `embedding_model_not_found`                                                | `create_follow_up_task`                            |

`stale` means a reused retrieval no longer matches the Home corpus, so the Run
retrieves it again. A peer that predates `durable_memory_budget` and
`embedding_model_not_found` receives `context_budget` and `provider_contract`
instead, which offer no retry either.

- `wait`: the Run retries on its own schedule.
- `retry_unchanged_binding`: an authorized manual resume. It passes only if
  every pinned revision and current authority still hold; otherwise the Run
  pauses again at its next boundary. Resuming a local Run paused with
  `invalidated` answers `409` with `run_reads.kind` `source_changed` and
  changes nothing. Only the Run's person with `run.control` is told so;
  anyone else gets `403`.
- `create_follow_up_task`: a new Task with instructions the requester supplies.
  For a remote Run, the Home's follow-up endpoint creates it without parent or
  dependency links; for a local Run, create an ordinary Task.

The Run page of a local paused Run shows the cause and its next step, as the
remote pages do, and disables resume when the cause offers no
`retry_unchanged_binding`.

A local Run whose memory read journal fails pauses with `invalidated` when a
consumed source was corrected, withdrawn, deleted or expired, and with
`configuration` when its memory participant or provider changed. Lost read
authority keeps the generic authority pause of ADR 0013, so a revocation is
never reported as a source change. "Obtain fresh context and re-evaluate" is
not offered to a paused Run: a Run re-retrieves once only when a
reused retrieval goes stale before it is sent (ADR 0020).

A recorded Run dependency requires `memory.read` on that Run's private memory
only after it has actually read memory; an empty read journal adds no
private-memory authority requirement. Direct disclosure of a Run keeps its
own `memory.read` gate.
An invisible Federation dependency still reports `invalidated`: the peer's
current visibility response does not identify the reason.
