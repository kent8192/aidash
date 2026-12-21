---
status: accepted
---

# Keep BlobStore I/O outside database transactions and materialize Checkpoint Trees asynchronously

Require `&mut OutsideTx` on every `BlobStore` I/O boundary, protect in-flight
uploads through the unified `core_blob_uploads` staging reservation protocol,
materialize each saved Task Layer checkpoint at most once into an immutable
Checkpoint Tree through the ADR 0217 outbox, and isolate blocking archive work
behind `spawn_blocking`, spool budgets and static checks.

## Context

During the [OCR rig](https://github.com/kent8192/aidash/issues/1819), a child
Work Queue item inheriting a 1.81 GB parent Task Layer checkpoint entered an
infinite `lease_lost` rollback loop (#2101):

1. `Guard::mount_task_layer` held an open `Access` transaction across
   `pods::tool_context` -> `task_pods::place_for_tool` -> `fold::snapshot_of`
   -> `fold::capture_parent_with`, opening a nested `placement_tx` (#1853) that
   held Space, Pod ledger and source Layer locks for 347–488 s.
2. While holding both transactions, `capture_parent_with` downloaded the tar
   archive from `BlobStore`, unpacked every file, hashed it and uploaded each
   file through `bases::store_content_with` (`blobs.put_if_absent` under held
   locks, #1903).
3. `snapshot.rs` performed synchronous `std::fs` and SHA-256 tar parsing on the
   async task without `tokio::task::spawn_blocking`, starving the same-task
   `keepalive` branch in `tokio::select!` until the 300 s worker lease expired.
4. Because `LayerCheckpoint` stored only the raw archive digest and not a
   reusable tree, every inheriting child Task, retry, Fold, Stint Rebase and
   inspection repeated the full download, unpack and upload.

[ADR 0219](0219-the-server-never-calls-the-runner-while-a-database-transaction-is-open.md)
moved Runner calls outside transactions,
[ADR 0224](0224-the-server-never-calls-a-model-or-embedding-provider-while-a-database-transaction-is-open.md)
moved model and embedding calls outside transactions and
[ADR 0234](0234-enforce-transaction-boundaries-and-task-isolation-at-compile-time.md)
enforced those boundaries at compile time with `OutsideTx`, but `BlobStore`
remained outside that boundary.

This decision supplements
[ADR 0217](0217-the-server-runs-the-task-layer-state-machines-and-the-runner-only-observes.md),
[ADR 0219](0219-the-server-never-calls-the-runner-while-a-database-transaction-is-open.md),
[ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md),
[ADR 0224](0224-the-server-never-calls-a-model-or-embedding-provider-while-a-database-transaction-is-open.md)
and
[ADR 0234](0234-enforce-transaction-boundaries-and-task-isolation-at-compile-time.md).

## Decisions

### 1. Extend `&mut OutsideTx` to `BlobStore` and unify staging reservations on `core_blob_uploads`

- Require `&mut OutsideTx` on all real I/O methods of `BlobStore`
  (`get`, `put_if_absent`, `put_stream`, `exists`, `delete`, `delete_tenant`)
  in `crates/aidash-application/src/ports/blob_store.rs`. Keep debug/test
  `provider_io::require_no_transaction` assertions at `BlobStore` entrypoints
  for defense in depth.
- Retire `task_pods::bases::store_content_with` and eliminate `blobs.exists()`
  checks inside `register_content_with` so no database transaction ever calls
  `BlobStore`.
- Promote the existing `core_blob_uploads` table (already used by
  `capability_objects.rs` to protect in-flight uploads from upload cleanup) into
  the single cross-subsystem durable staging reservation ledger:
  1. **Batch reserve (short tx)**: In bounded chunks (for example 512 digests),
     query `core_blobs` to skip already-registered digests and insert bounded
     `lease_until` rows into `core_blob_uploads` only for missing digests.
  2. **Upload (`&mut OutsideTx`, no tx)**: Run `blobs.put_if_absent` for the
     reserved digests under a bounded concurrency limit.
  3. **Promote (short tx, no `BlobStore`)**: Re-verify reservations, register
     the uploaded digests in `core_blobs` with quota accounting, release the
     reservations and record the referencing manifest or version.
- Because `core_blob_uploads` holds the GC-protection contract across all
  subsystems, upload cleanup never collects a digest with a live reservation and
  expired reservations from crashed workers are reclaimed automatically without
  holding locks across network I/O.

### 2. Materialize each checkpoint once into a Checkpoint Tree via the ADR 0217 outbox

- Introduce the **Checkpoint Tree** domain concept (`CONTEXT.md`): an immutable,
  content-addressed file tree and layout (`SpaceBaseVersion` + `layout.json`)
  derived from a saved `Task Layer checkpoint`.
- Add orthogonal derivation fields on `execution_layer_checkpoints` rather than
  expanding `LayerState`:
  - `materialization_state` (`NotRequested`, `Pending`, `Ready`, `Failed`),
  - `materialized_version_id` and `inherited_version_id` (pointing to
    `execution_space_base_versions`),
  - `materialization_attempts` (bounded retries).
    Keeping materialization orthogonal to `LayerState` allows a saved checkpoint
    to materialize regardless of whether its parent Layer is `Active`, `Stowed` or
    `Released`.
- Drive on-demand materialization through the existing `TaskLayerCommand` outbox
  with `Command::MaterializeCheckpoint { checkpoint_id }`:
  - When a consumer needs a saved checkpoint whose `materialization_state` is
    `NotRequested`, a short transaction transitions it to `Pending`, enqueues
    `Command::MaterializeCheckpoint` and returns without opening the archive.
  - Once `Ready`, all subsequent consumers inherit or read the Checkpoint Tree
    in an O(1) short transaction by version ID without re-downloading or
    re-unpacking the tar.
- Unify all five `SavedSnapshot` / `Snapshot::of_copy` consumers on Checkpoint
  Trees so the outbox Materializer is the **only** production site that opens a
  raw checkpoint tar:
  1. Child Task inheritance (`fold::snapshot_of`): waits on
     `PlacementWait::Checkpoint` until `Ready`, then wakes via the existing
     checkpoint-wait path.
  2. Retry inheritance (`fold::RetrySource::Layer`): waits on
     `PlacementWait::Checkpoint` until `Ready`.
  3. Fold (`fold.rs`): defers via the existing `TaskLayer.fold_pending` path and
     resumes in `fold::complete_pending` once `Ready`.
  4. Stint Rebase (`stint.rs`): follows ADR 0219 decision 5 (queues
     materialization and stays pinned to its previous Space Base until the next
     Stint).
  5. Inspection (`inspection::prepare_system_changes`): enqueues materialization
     and returns a retryable/pending status rather than unpacking a potentially
     multi-gigabyte tar inside an HTTP request handler.
- Edge-case invariants:
  - **Bounded failure**: Transient `BlobStore` or spool-saturation errors retry
    with exponential backoff; permanent failures (corrupted tar, checksum
    mismatch, or exhausted attempts) settle `materialization_state = Failed` so
    waiting children and Folds terminate cleanly instead of looping forever.
  - **Generation and discard fencing**: Before committing the finalized
    Checkpoint Tree, the final short transaction re-checks the checkpoint and
    Layer discard/wipe state; obsolete work discards its publication and
    releases reservations per ADR 0217.
  - **GC preservation**: Include `execution_layer_checkpoints`
    (`materialized_version_id` and `inherited_version_id`) in
    `bases::collect_versions`'s live-reference filter so Checkpoint Trees are
    retained while their checkpoint exists and collected once deleted or wiped.
- **Phase 2 compatibility (#2018)**: Keeping the Checkpoint Tree contract
  separate from the tar transport lets a future Rust Runner
  (`aidash-pod-helper`) upload content-addressed files and a manifest directly
  to `BlobStore` and mark the checkpoint `Ready` immediately, eliminating
  server-side tar unpacking altogether without changing consumers.

### 3. Remove open `Access` transactions across `Guard::mount_task_layer`

- Integrate with the `#2015` (ADR 0234) `WorkerAuthority` migration so
  `Guard::mount_task_layer` no longer holds an open `Access` transaction across
  `pods::tool_context`, `task_pods::place_for_tool` or `try_ensure_staged`.
- Each phase borrows `&mut OutsideTx` at the outer orchestration layer and opens
  a short `Access::scoped` / `Pool::scoped` transaction only for its database
  work, making nested transactions (#1853) unrepresentable at compile time.

### 4. Isolate blocking archive work, bound spool usage and enforce statically

- Move all synchronous tar parsing, file slicing and SHA-256 hashing in
  `task_pods/snapshot.rs` behind a `tokio::task::spawn_blocking` boundary
  governed by a concurrency limit and a spool-capacity budget compatible with
  the worker spool budget introduced in #1957 (ADR 0228).
- Isolate `aidash-harness` `keepalive` renewals onto a dedicated task via
  `TaskGroup` (ADR 0234) so step work can never starve lease renewal polling.
- Add a check in `scripts/static_checks.py` (within the existing CI `scope`
  job's 3-minute budget) forbidding synchronous `std::fs` and blocking file I/O
  in non-test `async` contexts outside explicit `spawn_blocking` boundaries and
  audited startup allowlist entries.

## Considered Options

- **Keep `blobs.exists()` inside `register_content_with` (no staging
  reservation)**: Rejected because `exists()` is still external `BlobStore` I/O
  inside a transaction, breaking the uniform `&mut OutsideTx` invariant and
  leaving registration vulnerable to `BlobStore` stalls.
- **Create a `task_pods`-specific reservation table**: Rejected because
  `core_blob_uploads` already owns upload cleanup protection; splitting GC
  liveness across multiple tables invites drift and premature deletion.
- **Eagerly materialize every checkpoint during `TakeSnapshot`**: Rejected
  because most Stint checkpoints are never inherited or folded after a later
  checkpoint supersedes them; on-demand materialization avoids wasted I/O and
  storage while still giving O(1) fan-out to Work Queue children.
- **Add `LayerState::Materializing` to the Layer state machine**: Rejected
  because a parent Layer must remain able to run, stow or release independently
  while a saved checkpoint materializes for child Tasks.
- **Unpack synchronously inside `inspection::prepare_system_changes` or the
  first child's `place_for_tool`**: Rejected because a single 1.8 GB archive
  still stalls request handlers or worker leases for minutes and duplicates the
  tar-unpacking boundary.

## Consequences

- No database transaction can invoke `BlobStore`, `Runner`, or model/embedding
  providers; violations fail to compile once callers migrate onto `OutsideTx`.
- Work Queue fan-out over a large parent checkpoint unpacks the archive once in
  the background and places every child Task in a short O(1) transaction.
- Unmaterialized inspections and first-time child placements incur one async
  outbox round-trip before returning ready results, matching ADR 0219's
  existing wait contract for unsaved checkpoints.
- `bases::store_content_with` (#1903) and all five inline `SavedSnapshot`
  unpacking paths are eliminated in favor of one fenced Materializer.

## Rollout

Stacked on `#2015` PR 3 (`feat/issue-2015-task-group-and-static-checks`, #2096)
and coordinated with `#2015` PR 4 (`WorkerAuthority`):

- **PR 0 (Docs)**: This ADR and the `Checkpoint Tree` entry in `CONTEXT.md`.
- **PR 1 (`BlobStore` boundary & `core_blob_uploads` unification)**: Require
  `&mut OutsideTx` on `BlobStore` I/O, add `provider_io::require_no_transaction`
  defense-in-depth, promote `core_blob_uploads` to the shared batch reservation
  protocol and retire `bases::store_content_with` (#1903).
- **PR 2 (Checkpoint Tree materializer & blocking-I/O guardrails)**: Add
  `execution_layer_checkpoints` materialization columns, `collect_versions` GC
  protection, `Command::MaterializeCheckpoint` outbox worker, `spawn_blocking`
  - spool-budgeted tar reader and the `scripts/static_checks.py` async sync-FS
    check.
- **PR 3 (Consumer cutover & verification)**: Migrate all five consumers
  (`snapshot_of`, `RetrySource::Layer`, `Fold`, `Stint Rebase`, `Inspection`)
  onto Checkpoint Trees, remove open `Access` tx across
  `Guard::mount_task_layer`, isolate harness `keepalive` and verify against the
  `#1819` 1.81 GB checkpoint OCR rig (zero `lease_lost` loops, zero
  `second_transaction` / `blob_upload` waits under transaction, concurrent
  sweeps unblocked).
