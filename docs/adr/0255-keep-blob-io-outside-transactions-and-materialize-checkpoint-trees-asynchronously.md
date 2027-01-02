---
status: accepted
---

# Keep BlobStore I/O outside database transactions and materialize Checkpoint Trees asynchronously

Separate database transaction ownership from `BlobStore` I/O through fenced
staging and deletion protocols, materialize each saved Task Layer checkpoint
into one adopted immutable Checkpoint Tree via a dedicated outbox execution
loop with idempotent retry, isolate blocking archive work under bounded spool
and file-descriptor limits, and decouple `open_stint` / `keepalive` from open
transactions and same-task polling.

## Context

During the [OCR rig](https://github.com/kent8192/aidash/issues/1819), a child
Work Queue item inheriting a 1.81 GB parent Task Layer checkpoint entered an
infinite `lease_lost` rollback loop (#2101):

1. `Guard::mount_task_layer` held an open `Access` transaction across
   `stint::needs_mount`, `pods::tool_context` -> `task_pods::place_for_tool` ->
   `fold::snapshot_of` -> `fold::capture_parent_with`, `try_ensure_staged` and
   `stint::mounted`, opening a nested `placement_tx` (#1853) that held Space,
   Pod ledger and source Layer locks for 347–488 s.
2. While holding both transactions, `capture_parent_with` downloaded the tar
   archive from `BlobStore`, unpacked every file, hashed it and uploaded each
   file through `bases::store_content_with` (`blobs.put_if_absent` under held
   locks, #1903).
3. `snapshot.rs` performed synchronous `std::fs` and SHA-256 tar parsing on the
   async task without `tokio::task::spawn_blocking`, while
   `aidash-harness/src/execution.rs` still polled the `keepalive` heartbeat
   timer in the same `tokio::select!` as the step (even though `worker.rs`
   already ran the DB renewal query on an isolated task via #1983). The
   combination of synchronous polling stalls, long out-of-band I/O and held row
   locks exceeded the 300 s worker lease on every attempt.
4. Because `LayerCheckpoint` stored only the raw archive digest and not a
   reusable derived representation, every inheriting child Task, retry, Fold,
   Stint Rebase, Stowed Layer read, inspection and restore-size calculation
   repeated the archive download and unpacking.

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

## Three separated completion boundaries

Implementing this redesign safely requires separating three distinct completion
gates rather than coupling all of them into PR 1:

1. **#2101 gate (Asynchronous Checkpoint Tree + blocking/lease isolation)**:
   Eliminate multi-minute archive unpacking and uploads from child/retry
   placement and `open_stint`. `open_stint` also installs a Stint Rebase, so
   this gate closes only after the Stint Rebase consumer has moved (PR 3B).
2. **#1903 gate (All `task_pods` writes free of held-lock `BlobStore` I/O)**:
   Migrate Fold, Stint Rebase, manifest publication and Stowed/restore-size
   readers onto Checkpoint Trees and fenced staging reservations, then delete
   `bases::store_content_with` and remove `Arc<dyn BlobStore>` from `Locked`.
3. **Full `BlobStore` `OutsideTx` enforcement gate (aligned with #2015 PR 8 and
   #2016)**: Seal every remaining `BlobStore` API behind `OutsideTx` only after
   the #2015 subsystem migrations (Knowledge, Media, Drive staging companion)
   and an independent durable Restore-exclusion protocol for `tenant_purge` /
   `node_purge` (explicitly kept separate in #2016) have landed.

## Decisions

### 1. Fenced `BlobStore` staging, deletion mutual exclusion, stream publication and staged `OutsideTx` enforcement

#### 1a. Mutual exclusion between out-of-tx `DELETE` and out-of-tx `PUT`

Current GC (`reclamation.rs`, `capability_objects.rs`) holds the digest
advisory lock until physical `BlobStore::delete` finishes. Moving `DELETE` and
`PUT` outside transactions without a deletion state machine would open a silent
data-loss race (GC commits zero-owner check -> writer reserves digest and sees
`AlreadyPresent` -> GC runs physical `DELETE` -> writer promotes a catalog row
pointing at a deleted object).

Prevent this at both the metadata layer and the physical object layer:

- **Durable deleting state & generation**: Before starting physical `DELETE`,
  GC commits a durable `deleting` state with a `deletion_generation` of its own
  for `(tenant, digest)` while holding the digest lock and confirming zero live
  owners (including live `core_blob_uploads` reservations). While `deleting` is
  active, new writers cannot adopt or promote that generation.
- **Physical key generation isolation**: Store new objects under a
  generation-scoped physical key (`storage_generation` recorded on `core_blobs`
  and `core_blob_uploads`). Every catalogue row and every writer names one,
  including Artifact and TUS uploads; there is no key without a generation, and
  stores written by earlier builds are not supported (see the Compatibility
  gate). A generation is a random 62-bit number and never reused. It is not a database sequence, because Cells with their own
  PostgreSQL ([ADR 0198](0198-cells-of-plain-postgresql.md))
  share one object storage and would draw the same number. A delayed `DELETE`
  targeting generation $g$ can therefore never delete a newer `PUT` at another
  generation, across all `BlobStore` backends
  (S3, GCS, `LocalBlobStore`, `MemoryBlobStore`) without relying on backend-only
  conditional delete extensions.
- **Uncertain delete reconciliation**: If a worker crashes after issuing
  physical `DELETE` with an unknown outcome, the durable `deleting` row remains
  reconcilable by re-issuing idempotent `DELETE` for that exact
  `storage_generation` before clearing the deleting state. Node purge follows
  the same protocol. It commits the marker with one of its transactions, and
  deletes the object and clears the marker with the next, so that its own
  fences, which exclude a Restore, still cover the delete.
- **A lost object is repaired at a new generation**: A writer that finds a
  catalogued object gone moves its reservation to a fresh generation, stores the
  bytes there and points the catalogue row at it. It never writes the lost
  generation again, because a `DELETE` of it may still be under way, and it
  never accepts another generation as proof, because nothing protects that one.
- **An upload that outlives its reservation**: A writer that finishes after its
  reservation expired, or after another writer catalogued another generation,
  records its own generation as an expired reservation. The same sweep then
  deletes that object, so no uncatalogued copy stays behind.

#### 1b. Two-phase stream publication for digest-unknown uploads (`TakeSnapshot`)

`BlobStore::put_stream` currently writes a temporary object while computing
SHA-256 and immediately calls `copy_if_not_exists` to the final key before the
caller learns the digest (`outbox.rs` -> `register_content`). Eliminating
`blobs.exists()` inside `register_content_with` requires splitting stream
publication into two phases (requiring no Runner wire-format changes):

1. **Stage (`OutsideTx`)**: Stream bytes to a temporary object, compute verified
   `(digest, size)` and return a staged handle without publishing the final key.
2. **Reserve (short tx)**: Check `deleting` state, bind a `core_blob_uploads`
   reservation to `(tenant, digest, size, storage_generation)` and commit.
3. **Publish (`OutsideTx`)**: Copy/expose the staged object to its
   generation-scoped final key and delete the temporary object.
4. **Promote (short tx, no `BlobStore`)**: Verify the reservation, record
   `core_blobs`, atomically transfer ownership to the referencing row and
   release the reservation.

#### 1c. Liveness of existing `core_blobs` and `core_blob_uploads` unification

- **Never skip reservation for existing `core_blobs` unconditionally**: A row
  present in `core_blobs` during planning can still become unreferenced and be
  reclaimed before promote. Only skip a temporary pin/reservation when an
  existing owner is guaranteed to outlive the promote transaction; otherwise
  take a lightweight temporary pin/reservation for the digest. At promote,
  re-verify every digest's presence, size, non-deleting state and ownership
  generation, and consume reservations atomically with durable references.
- **Preserve uncatalogued `AlreadyPresent` verification**: Retain the
  `capability_objects::store_verified` guarantee that an `AlreadyPresent` blob
  not yet in `core_blobs` is verified before catalog adoption.
- **Never release a volume on the word of the catalogue alone**: A snapshot
  whose digest is already catalogued confirms that the object exists. A lost
  object is stored again from the staged copy under a new generation before the
  checkpoint counts as saved
  ([ADR 0180](deprecated/0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md)).
  The other way round, a copy the store does not hold is `Missing` only for the
  generation the store was asked for. The transaction that records it reads the
  catalogue again under the digest lock; if the row names another generation
  now, or a writer holds the lock, the copy is looked for again.
- **Explicit reservation kinds and quota isolation on `core_blob_uploads`**:
  Keep `core_blob_uploads` as the single cross-subsystem GC-protection ledger
  (already in `BLOB_OWNERS`), but distinguish reservation kinds (`purpose`,
  owner identity, generation, renewal/expiry rules) so `tus_id`, `assembling`,
  `used_bytes` / `reserved_bytes` and conversion-credit semantics in
  `capability_objects` are never corrupted by Checkpoint Tree or Space Base
  uploads. Because regular GC treats any surviving reservation row as an owner,
  expired-reservation reclamation must keep pace with chunked materialization
  uploads. It runs in a maintenance loop of its own and releases a whole page of
  rows before it deletes any of their objects, a few at a time. A page starts no
  delete after 60 seconds; the rest stay behind their deleting markers for
  reconciliation. A slow object store therefore delays neither other
  reservations nor the upload sweeps.
- **Quota accounting for tar + derived files**: Retaining a 1.81 GB tar
  alongside unpacked files can temporarily double stored bytes when
  deduplication does not apply. Classify quota exhaustion separately from
  permanent archive corruption so materialization can recover once quota is
  freed or increased rather than transitioning to permanent `Failed`.
- **Lock ordering compatibility (#2016)**: Define lock order across
  `core_blobs`, `core_blob_uploads`, `core_quotas`, `execution_space_base_versions`
  and `execution_layer_checkpoints` respecting existing TUS (`quota -> try-blob`)
  and standard (`blob -> quota`) paths without introducing blocking lock cycles.

#### 1d. `OutsideTx` stream ownership and staged enforcement

- **Cover response consumption, not just `get()` initiation**: Returning an
  unbounded owned `BlobReader` from `get(&mut OutsideTx, ...)` would allow a
  caller to open a DB transaction while continuing to stream the body,
  violating ADR 0234. Scope stream consumption to the external-I/O borrow, use
  combined transfer operations for cross-service pipelines (`Runner -> BlobStore`,
  `BlobStore -> Runner`), or run independent stream owners inside a `TaskGroup`
  bounded pipeline (and independent authorized stream owners for HTTP
  responses).
- **Runtime enforcement across crate boundaries**: Because
  `provider_io::require_no_transaction` is internal to `server`, route runtime
  transaction checks at `BlobStore` boundaries through `OutsideTx`'s task root
  check (`OutsideTx::assert_current_task` / registered root check) so
  `aidash-application` and `aidash-integrations` enforce the same invariant.
- **Staged rollout**: Enforce `OutsideTx` on `task_pods` and the shared
  reservation path first; leave `tenant_purge` and `node_purge` (which
  intentionally hold `restoration_pool` locks during deletion until a dedicated
  Restore-exclusion protocol is designed per #2016), Drive staging companion
  (#2015 PR 7) and remaining subsystems to complete before sealing legacy
  untyped `BlobStore` entrypoints in the final enforcement PR (#2015 PR 8).
- **Retire `bases::store_content_with` after all callers migrate**: Remove
  `bases::store_content_with`, `blobs.exists()` inside `register_content_with`,
  and `Arc<dyn BlobStore>` on `Locked` once all `task_pods` consumers have moved
  off inline uploads (PR 3B).

### 2. Checkpoint Tree information model, fixed capture provenance and unified consumers

#### 2a. Three-part Checkpoint Tree + verified restore footprint

A merged `SpaceBaseVersion + layout.json` alone loses the distinction between
files inherited unchanged from a parent and files written or touched in this
Task's physical upper (needed for Fold `upper` membership, `ctime_ns`, cleanup
receipts, Inspection `system_changes`, and Stint Rebase special paths).

A **Checkpoint Tree** therefore consists of four immutable artifacts derived
together from one archive pass:

1. **Upper manifest**: Every entry physically present in the checkpoint archive
   with path, kind, digest, size, metadata, `ctime_ns`, whiteout, opaque,
   hardlink, symlink and FIFO attributes.
2. **Effective work version** (`SpaceBaseVersion`): Merged work tree ready for
   direct child inheritance.
3. **Inherited layout version** (`SpaceBaseVersion`): Complete filesystem layout
   and referenced blobs ready for Runner restoration.
4. **Verified restore footprint**: Distinct recorded measurements separating
   archive size, retained blob bytes and deduplicated uncompressed restore bytes
   (counting hardlink byte ranges once, matching `snapshot::tar_uncompressed_bytes`).

#### 2b. Fix capture provenance at checkpoint save time

Materialization must **never** reconstruct its input base, inherited layout or
patch from the live `TaskLayer` row (which may rebase or change before async
materialization runs). Fix immutable capture provenance at checkpoint save time:

- `checkpoint_id`, archive `digest` and archive `size`,
- `tenant`, `scratch_space_id`, `layer_id`,
- `capture_task_generation`,
- `input_base_version_id` and `input_inherited_version_id` (explicitly named
  separately from output `output_effective_work_version_id`,
  `output_upper_manifest_version_id` and `output_inherited_layout_version_id`),
- `input_patch_provenance`, `space_ancestor_id` and `space_ancestor_seq`, the
  position of that Space Base in the lineage log (ADR 0253 §3), so a child of a
  Layer rebased since then does not take later Folds for its own start,
- `derivation_format_version`.

The request records these inputs, and the Runner reads the volume some time
later. A Pod that started in between may have run with another base, inherited
layout or patch, or have installed the patch, so a command may have written over
inputs that the record does not name. The server does not save such a copy and
asks for it again 10 seconds later. While that Pod still starts no command runs
(#1731), and the copy counts as one taken against the recorded inputs.

Do not guess provenance from live Layer state for legacy pre-migration
checkpoints whose capture inputs cannot be uniquely reconstructed; treat them
through an explicit legacy/unreconstructable fallback path.

Separate **physical upper at capture** from **logical `uninstalled_patch` at
consumption**: the Materializer derives only the physical capture inputs and
never bakes a live Layer's current `uninstalled_patch` into the Checkpoint Tree;
each consumer applies its existing patch semantics on read.

#### 2c. Unify all eight archive consumers (keeping live inspection independent)

The Materializer becomes the sole production site that opens a saved checkpoint
archive across all eight consumers:

1. **Child Task inheritance (`fold::snapshot_of`)**: Pins the chosen saved
   checkpoint ID on first wait (clarifying ADR 0219's "newest saved copy" so a
   fast-checkpointing parent cannot starve a waiting child) and preserves Work
   Queue logical Item Layer input sharing (`fold.rs:941–974`).
2. **Retry inheritance (`fold::RetrySource::Layer`)**: Preserves
   `require_complete`, previous-attempt provenance and retained/result fallback.
3. **Fold (`fold.rs`)**: Reads the copy its Task's completion asked for, or a
   later one (ADR 0219 decision 4): Upper manifest + consumer patch semantics to
   preserve upper-only filtering, ignore rules, plugin validation, child merges
   and cleanup receipts. Defers via `TaskLayer.fold_pending` and updates
   `events.rs` selection predicates so `Pending` materializations do not spin
   the 32-item maintenance batch; triggers `complete_pending` on Tree
   `Ready`/`Failed` as well as `Answer::Snapshot`.
4. **Stint Rebase (`stint.rs`)**: Reads Upper manifest + current lower +
   uninstalled patch + special paths, staying pinned to the previous Space Base
   while materialization is `Pending` (ADR 0219 decision 5).
5. **Inspection (`inspection.rs`)**: For saved copies (no live volume), enqueues
   materialization and returns a retryable/pending status instead of unpacking
   in an HTTP request handler. **Live volume inspection (`Snapshot::from_volume`)
   remains an independent path** (with blocking tar parsing isolated via
   `spawn_blocking`) so recent writes after the last checkpoint stay visible
   without altering API latency or semantics.
6. **Stowed Layer Scratch reads (`view.rs` -> `fold.rs::recovered_version`)**:
   Reads the Checkpoint Tree for the checkpoint selected by `layer.restore`.
   A Layer can be rebased while it is Stowed, which moves its Space Base but not
   the saved tree. When the current base or inherited layout differs from the
   capture's, the read composes the tree's physical upper and the uninstalled
   patch over the current one, as the resumed Task will see it.
7. **Restore size computation (`fold.rs::compute_restore_bytes_with`)**: Reads
   the Checkpoint Tree's verified restore footprint instead of calling
   `download_verified_blob` + `tar_uncompressed_bytes`. Placement uses that
   measurement, plus what installing an uninstalled patch writes (one file for
   each path it changes, added up when the patch is made), for the volume check
   ([ADR 0210](0210-task-layer-storage-grows-with-use.md)). The
   archive's own length includes tar headers and padding and could refuse a
   Layer that fits. Until the tree is ready it may only ask for a larger
   volume; when it exceeds the ceiling, placement asks for the tree and waits.
8. **Resuming a Layer on a new volume (`inherit.rs::resume`, #2713)**: A Stowed
   Layer, one that was handed over and one that lost its volume (ADR 0278) all
   start from the copy `layer.restore` names. The server turns that copy into
   files and the Runner restores none, so the placement asks for the tree and
   waits for it. The copy's inherited layout becomes the Layer's inherited
   version. The Layer's own work files become its boot patch: every file the
   copy's upper holds and every other path that differs from the Layer's Space
   Base. That patch takes the place of one the copy lacks, so it also names each
   path which that one had changed there: a file it deleted stays deleted. The
   next Pod writes the patch before the first command, so the new volume holds
   these files as the Task's own changes and a Fold publishes them.
   Until a command ran there, the Pod gives each of them the metadata the layout
   recorded, links the names that the copy had for one file, and removes a folder
   that the copy did not show together with the files it has in the base.

**Which copies hold the Layer's boot patch.** A Pod writes the whole patch before
it reports ready, and the server marks the patch installed once it sees that Pod
running. A copy taken under that mark holds the patch, and any other copy lacks
some of it. Where such a copy stands for the Layer's current files, every
consumer lays the whole patch over it, as the next Pod will. Only a copy that
is older than the patch of a volume in use is read as it was taken. A patch
deletes files: where a folder or a link took the place of one, that member stays.

A Pod that ended before it got ready may have written only some of a patch that
gives a copy back. A copy of its volume does not say which names were one file,
which folders were deleted or what was left to write. No command ran on that
volume, so the copy given back, with the patch over it, says all of that, and
every consumer reads it in place of the later one. They have to agree on this: a
Stint's patch names only what differs from the copy the Stint read, and a Fold
that laid it over another copy would lose the Task's files.
`boot_patch.rs` holds these rules for all consumers.

### 3. Orthogonal state machine transitions, dedicated outbox execution, wake & failure contracts

#### 3a. Domain reducer ownership and DB constraints (ADR 0217)

Keep materialization state orthogonal to `LayerState` on
`execution_layer_checkpoints` (`materialization_state`: `NotRequested | Pending
| Ready | QuotaBlocked | Failed`, output version IDs,
`materialization_attempts`, `materialization_error_kind`), but route **every**
state transition (request, completion, transient/quota pause, permanent failure,
invalidation) through the domain reducer (`scratch::lifecycle::next`), storing
the state update and `Command::MaterializeCheckpoint` atomically in the same
transaction.

Enforce structural invariants with PostgreSQL constraints:

- `Ready` requires all output version references and verified footprint fields
  to be non-null.
- `Pending` / `Ready` require a valid saved checkpoint; `Missing` or deleted
  checkpoints invalidate pending publication.
- Output version FKs use the composite `(tenant, scratch_space_id, id)`
  identity.
- `materialization_attempts >= 0`.
- For rolling upgrades, ship outbox enum deserialization support for
  `Command::MaterializeCheckpoint` before enabling enqueueing. The upgrade
  that introduces this decision is not a rolling one; see
  [Compatibility gate](#compatibility-gate).

#### 3b. Dedicated outbox loop, bounded chunked construction & idempotent retry

- **Dedicated executor (never block foreground)**: Reuse the durable
  `execution_task_layer_commands` table, but run `Command::MaterializeCheckpoint`
  on a **dedicated background execution loop** with its own concurrency cap and
  spool permit acquisition **before** claiming. Explicitly exclude
  `MaterializeCheckpoint` from `outbox::run_layer_now` (called by `pod_start`)
  and from the serial `operations.rs` maintenance pass (`events::deliver` ->
  `outbox::run` -> `wait_release::maintain`).
- **Heartbeat-renewed claims & idempotency**: Extend long-running
  materialization claims with an independent heartbeat loop and fence final
  publication on an unexpired claim lease (avoiding the default 5-minute claim
  expiry and 32-command pre-claim starvation). Separate `command.attempts` from
  `materialization_attempts` so DB contention or temporary permit saturation
  never burns permanent failure budget. Maintenance repairs orphaned `Pending`
  checkpoints lacking an active command. Because crash recovery retries work,
  the guarantee is **one adopted Checkpoint Tree per checkpoint with idempotent
  retry** (not literal once-only execution).
- **An attempt owns its claim**: Every claim carries a new token. Renewal, the
  final publication, the recorded outcome and recovery all check that token
  and the lease in their own transaction, so an attempt that was taken over
  changes nothing and wakes nobody, and a late recovery of the old attempt does
  not end the new one. A worker claims exactly the command it reserved spool bytes for. The
  reservations of its uploads are renewed for as long as an upload runs.
- **What does not count as an attempt**: A refused or serialized database
  transaction, a digest that is being deleted and a missing spool reservation
  are retried without spending the archive's attempts. A full Tenant quota or a
  full spool disk is `QuotaBlocked`. A stored archive that stops delivering
  while it is read is a storage failure like any other: it is `Transient` and
  counts, so a tree that can never be read ends as `Failed`.
- **Bounded chunked construction (scoped O(1) guarantee)**: O(1) placement
  applies specifically to **adopting an already-`Ready` Checkpoint Tree by
  version ID** (not the whole placement path). Materialization itself must
  perform reservation, `core_blobs` registration and `SpaceBaseVersion`
  membership construction in bounded chunks (keeping in-progress versions
  invisible to consumers and protected from GC) so final publication is a short
  transaction even for tens of thousands of files.

#### 3c. Event interactions, wake semantics and consumer failure matrix

- **Checkpoint vs. Layer generation lifetime**: Because Pod stops and hand-overs
  advance `task_generation` while retaining saved checkpoints, materialization
  fences on **checkpoint validity, discard/wipe/forget state and claim lease**,
  not current Layer `task_generation`:
  - Multiple waiting children on an unsaved parent coalesce snapshot capture and
    trigger materialization once after save.
  - Saving a newer checkpoint `C2` while `C1` is `Pending` does not invalidate
    `C1`.
  - Parent Pod stop, replacement, Stow or Release does not abort `C1`
    materialization while `C1` remains saved.
  - `Missing`, `forget_copies`, manual clear, Thread wipe or Layer discard
    invalidates `Pending` publication, releases reservations and re-evaluates
    waiters.
  - Hand-over preserves saved checkpoint history and prevents stale waits from
    applying to the replacement Task.
- **Wake and deadline separation**: Record the pinned target `checkpoint_id` on
  checkpoint waits. Distinguish snapshot/materialization waits from capacity
  shortages (`Budget` / `Cluster`) so `operations/pods.rs` capacity deadlines do
  not prematurely bounce Work Queue items while a large Checkpoint Tree is
  actively materializing. A capacity shortage met on the way keeps the pinned
  checkpoint, so the retry adopts the same copy. Trigger waiter re-evaluation
  after `Ready` / `Failed` commit by bringing the waiters' durable retry time
  forward, with that retry as the fallback if a notification is missed.
- **Consumer-specific `Failed` contract** (without falsely transitioning a
  saved checkpoint to ADR 0217 `Unsaved`):
  - **Child / Retry**: Explicit inheritance failure; never silently fall back to
    an empty Space Base.
  - **Resume**: The placement fails with the tree's reason. The copy stays
    saved, and no volume is made from an older copy or an empty base.
  - **Fold**: Folds run on workers of their own, so a slow upload holds
    neither the Materializer nor the Layer outbox. The Fold's transaction also
    settles the Work Queue item that waited for it and the item's attempt (ADR
    0253 settles an item only after its Fold): the completion before it leaves
    that attempt open, and a conflict or refusal settles it as failed. It takes
    the item's Card before the Space, as every other completion on that Card
    does. On `Failed`, clear
    `fold_pending`, retain results and record the failure reason
    in the Completion Message.
    What a Fold came to is recorded with the Completion Message as a result:
    published, conflict (named paths were left out), refused (none of the Task's
    own changes were taken) or participant failed (a completed child could not
    hand over all its files). A Layer without a saved copy that was discarded,
    or whose volume vanished, is refused with that reason, also when a new
    volume was asked for since but no sandbox mounted it. A patch laid for a
    volume no sandbox mounted is folded over the base. Only a Layer nothing
    was lost from publishes nothing and counts as published. The result goes to
    the one message the Task's current completion names, so a reopened Task's
    earlier completions keep theirs. A Work Queue item is released from that result, never from the words
    of the message. A child's result is reported once: to the parent's next
    Stint, which can still make up for it, or else to the parent's own Fold.
  - **Stint Rebase**: Stay pinned to the current Space Base, surface the notice
    and do not re-enqueue the same failed checkpoint unconditionally.
  - **Inspection / Stowed Scratch read**: Return a terminal failure distinct
    from retryable `pending`.
  - **Newer checkpoint**: Materializes independently of an older checkpoint's
    `Failed` state.
  - **Quota / storage exhaustion (`QuotaBlocked`)**: Recoverable once quota or
    storage headroom returns; never conflated with archive corruption.
- **GC preservation (`bases::collect_versions`)**: Protect all Checkpoint Tree
  output versions, in-progress construction versions and pinned capture input
  versions while referenced by any live checkpoint or in-flight materialization;
  versions already adopted by child Tasks remain live independently if the
  source checkpoint is later deleted.

### 4. `open_stint` / `Guard` transaction decoupling, bounded blocking I/O and structural guardrails

- **Coordinate `open_stint` and `Guard` with #2015 PR 4 (`WorkerAuthority`)**:
  Decouple the entire `open_stint` orchestration (`stint::needs_mount`,
  `pods::tool_context`, `stint::start`, `try_ensure_staged`, `stint::mounted`)
  and sibling `tool_context` callers from open `Access` transactions using
  `Pool::scoped_with` (and `Access::scoped` once introduced in #2015 PR 4).
  After re-entering short transactions, re-verify authorization, Run lease,
  Scratch Space membership, Pod/Task generation and target patch identity.
  Placement, Stint start and mount recording share one re-authorization at
  their commit point (`RunAuthority::hold`). The transaction that records the
  work first takes these locks, in this order, and keeps them until it commits:
  the policy and the credential; the Run's current grant, with `thread.read`
  decided again for its whole delegation chain; the per-Run revocation lock,
  under which the revocation marker is read; the worker's lease (owner, expiry,
  control and open Stint); the Run's binding and the Scratch Space. It then
  compares the Space, its wipe generation and the Layer and Pod generations with
  those the work was done for. A revocation has no row before it is written, so
  the side that revokes takes the same per-Run lock exclusively: it waits for a
  commit in progress, and nothing commits after it. A re-check after the commit
  is not enough, because it cannot take back a Pod or a Layer already recorded.
  A Run whose Home is another Node has an admission instead of a grant. After
  the policy and the credential, the transaction locks the Peer Mapping and the
  registration of the source, which must still name that credential, or for a
  Node of the same Tenant decides `node.use` again. It then holds the admission
  and decides `thread.read` on the Home's Thread with the local policy. That
  decision sees the source attributes and the transport that the Run's own
  lease gives it, so a deny limited to one source counts here too. The Home
  itself is asked when the lease comes back, because no transaction may span
  that call. A prepared command placed by
  the sweep rebuilds the same authority from what the operation saved. It and
  the other placements the server makes for itself have no worker lease to check.
- **Single-spool range extraction & bounded resources**: Replace `fold.rs`'s
  per-digest `HashMap<Digest, std::fs::File>` (and per-file tempfiles in
  `snapshot.rs`) with a single verified archive spool plus bounded range reads
  and bounded upload concurrency—avoiding double disk usage, file-descriptor
  exhaustion, duplicate hardlink extraction and concurrent `seek` races on a
  shared file handle. Hold concurrency permits and spool ownership until the
  `spawn_blocking` task actually exits on cancellation. No spool may hold bytes
  while it waits for another unfinished one: an archive of recorded length
  reserves all its bytes before it is claimed, and one process fills at most
  one archive of unknown length (live inspection) at a time. It takes that turn
  once the Runner answered, which can take half an hour, and gives it back when
  the stream delivers less than 1 MiB in 60 seconds. Open spool files are
  limited for as long as they live, from before their creation starts. The
  spools have a volume of their own whose size is also the process budget; a
  process that cannot use it fails to start. Define a standalone
  spool/memory budget interface in this stack (reconciling with #1957 / ADR 0228
  once that stack merges, since it is not yet present on this base).
- **Isolate the full `keepalive` heartbeat loop**: Move the heartbeat timer loop
  in `aidash-harness/src/execution.rs` (including terminal delivery) out of
  `tokio::select!` onto a dedicated task via #2096's `TaskGroup` and
  `DrainSupervisor`, preserving step cancellation on lease loss, full child join
  before recovery, surviving cleanup ownership on parent cancellation and
  non-blocking coexistence with step row locks.
- **Structural blocking-I/O guardrail**: Encapsulate blocking archive parsing
  and file I/O inside a private module reachable only through approved
  `spawn_blocking` async wrappers, and enforce that module boundary plus known
  synchronous `std::fs` / blocking-I/O calls in non-test async code via
  `scripts/static_checks.py` (within the CI `scope` job's 3-minute budget).

## Considered Options

- **Keep `blobs.exists()` inside `register_content_with` or rely only on
  `core_blob_uploads` without deletion fencing**: Rejected because `exists()`
  keeps external I/O inside DB transactions, while un-fenced out-of-tx `DELETE`
  allows silent data loss against concurrent `PUT` / `AlreadyPresent`.
- **Force `OutsideTx` across every `BlobStore` API in PR 1**: Rejected because
  it forces premature coupling with `tenant_purge` / `node_purge` Restore
  exclusion (#2016), Drive staging (#2015 PR 7) and Knowledge/Media migrations
  before #2101 can land.
- **Store only merged `SpaceBaseVersion + layout.json` as the Checkpoint Tree**:
  Rejected because Fold, Inspection and Stint Rebase require physical upper
  membership and metadata that cannot be reconstructed from a merged tree.
- **Run `MaterializeCheckpoint` on the existing foreground/serial outbox path**:
  Rejected because `outbox::run_layer_now` (`pod_start`) and `operations.rs`
  would again block Pod startup and Layer release behind multi-minute archive
  unpacking.
- **Eagerly materialize every checkpoint on `TakeSnapshot` or add
  `LayerState::Materializing`**: Rejected because unused Stint checkpoints
  would waste I/O and storage, and coupling to `LayerState` would serialize
  parent execution/stow/release behind child materialization.
- **Change the Runner checkpoint wire format from tar to direct manifest upload
  immediately**: Deferred to Phase 2 after #2018; keeping the Checkpoint Tree
  contract decoupled lets a future Rust Runner populate Checkpoint Trees
  directly without changing consumers.

## Consequences

- Deleting blobs and publishing blobs outside DB transactions are mutually
  excluded across metadata and physical storage generations.
- Multi-gigabyte parent checkpoints are unpacked by a dedicated, bounded
  background Materializer and reused across all eight consumers without
  re-reading the tar archive.
- `bases::store_content_with` (#1903) is retired cleanly only after all callers
  move to the fenced protocol, avoiding circular PR dependencies.
- Full `BlobStore` `OutsideTx` sealing aligns cleanly with #2015 PR 8 and #2016's
  separate Restore-exclusion design for `tenant_purge` / `node_purge`.

## Rollout

Stacked on `#2015` PR 3 (`feat/issue-2015-task-group-and-static-checks`, #2096)
and coordinated with `#2015` PR 4–8 and `#2016`:

- **PR 0 (Docs — #2102)**: This ADR and the `Checkpoint Tree` glossary entry in
  `CONTEXT.md`.
- **PR 1A (Fenced staging, deletion mutual exclusion & two-phase stream
  publication)**: Extend `core_blob_uploads` with reservation kinds/ownership,
  implement durable `deleting` state + `storage_generation` physical key
  isolation + uncertain-delete reconciliation, split `put_stream` into
  stage -> reserve -> publish -> promote, and preserve existing-digest liveness
  and lock-order discipline (#2016).
- **PR 1B (Bounded blocking archive engine & isolated `keepalive`)**: Move
  `snapshot.rs` onto a private `spawn_blocking` module using single-spool range
  reads with FD/spool/concurrency budgets, isolate the full harness `keepalive`
  heartbeat loop onto `TaskGroup` / `DrainSupervisor` (#2096), and add the
  structural blocking-I/O check to `scripts/static_checks.py`.
- **PR 2 (Checkpoint Tree schema, reducer, dedicated outbox & GC)**: Add
  immutable capture provenance, three-part Checkpoint Tree + restore footprint
  columns and DB constraints, route transitions through `scratch::lifecycle::next`,
  add the dedicated `Command::MaterializeCheckpoint` executor (excluded from
  `run_layer_now` and serial `operations.rs`) with heartbeat-renewed claims,
  bounded chunked construction, wake/deadline separation and `collect_versions`
  GC protection (shipping enum reader compatibility ahead of enqueue).
- **PR 3A (Placement & Stowed cutover)**: Migrate child inheritance
  (`snapshot_of`), retry inheritance (`RetrySource::Layer`) and Stowed Layer
  reads (`view.rs` / `recovered_version`) onto Checkpoint Trees; decouple
  `open_stint` / `Guard::mount_task_layer` and sibling `tool_context` callers
  with `#2015` PR 4 (`WorkerAuthority`). This does not close #2101 yet:
  `open_stint` still unpacks and uploads under its locks when it rebases.
- **PR 3B (Fold, Stint, Inspection & restore-size cutover — #2101 and #1903
  gates)**:
  Migrate Fold (including `events.rs` selection and `fold_pending` wake), Stint
  Rebase, saved-copy Inspection (keeping live volume inspection independent),
  and `compute_restore_bytes_with`; delete `bases::store_content_with`, remove
  `blobs.exists()` from `register_content_with` and remove `Arc<dyn BlobStore>`
  from `Locked`.
- **Final Enforcement (#2015 PR 8 / post-#2016 purge design)**: Enforce
  `OutsideTx` stream ownership across all remaining `BlobStore` callers
  (Knowledge, Media, Drive staging companion, `tenant_purge` / `node_purge` once
  Restore exclusion is designed) and seal legacy untyped `BlobStore` APIs.

### Compatibility gate

An older process does not know deleting markers, storage generations, Checkpoint
Trees or the materialize command. It would republish a digest a collector is
deleting, look for an object under a key without its generation and fail to
read the command. Old and new versions therefore never run together. This is
the upgrade order of [docs/orchestration.md](../orchestration.md), and a
production update already drains and backs up this way
([ADR 0082](0082-production-updates-take-a-pre-update-backup-that-excludes-the-home-recovery-ledger.md)):

1. Back up PostgreSQL and the object storage.
2. Scale the server and every worker to zero and wait until their Pods are gone.
   That stops all readers, writers, collectors, purges and Node purges of the
   old version. The Runner never calls the BlobStore, so it is not part of the
   gate.
3. Migrate, then start the new version everywhere.

Stores written by earlier builds are not supported. Those builds kept blobs
under keys without a generation, which two Cells could share and which a delayed
`DELETE` could still name. Aidash had no deployment when this was decided, so
the new version has no path for such keys: the migration refuses a database that
catalogues a blob without a generation. Create that database and its object
storage again.

Cells that share one object storage are upgraded together.

Reversing the migration is possible only while no blob is catalogued, no
reservation is bound to a generation, no deleting marker is left and no
materialize command or version under construction remains; the downgrade checks
this and refuses otherwise. Once the new version has stored a blob, go forward
or restore the backup from step 1.

## Required Verification & Regressions

Before closing #2101 and #1903, automated tests and live verification must cover:

1. Concurrent GC, reservation expiry, duplicate `PUT`, delayed `DELETE` across
   generations and uncertain-delete recovery on the same `(tenant, digest)`.
   This includes a delayed `DELETE` of a generation after its digest was stored
   again or repaired, and two databases that share one object storage.
2. Cross-tenant identical digest isolation and concurrent promotes near quota
   limits (`QuotaBlocked` recovery without permanent `Failed`).
3. Saving a newer checkpoint `C2`, Space Base Rebase, hand-over and wipe while
   `C1` is `Pending` / materializing.
4. Multiple concurrent child requests against an unsaved parent checkpoint with
   worker crash and orphan-`Pending` recovery, and an attempt whose claim was
   taken over: its publication and its late recovery change nothing.
5. Exact semantic parity across all consumers for whiteouts, opaque directories,
   hardlinks, symlinks, FIFOs and `uninstalled_patch`.
6. Materialization exceeding 5 minutes without stalling `pod_start`, Layer
   release or unrelated Scratch Spaces. This includes a checkpoint whose members
   are already stored, read from a slow `BlobStore`: the Space and Layer locks
   stay free meanwhile, no existing member is uploaded again, and the tree reads
   back complete.
7. Live `#1819` OCR rig verification on the 1.81 GB parent checkpoint: multiple
   children share one adopted Checkpoint Tree, pass `step 0` with zero
   `lease_lost` loops and zero `blob_upload` / `second_transaction` waits under
   transaction, and complete end-to-end work.
