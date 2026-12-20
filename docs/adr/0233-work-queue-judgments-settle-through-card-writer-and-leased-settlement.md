---
status: accepted
---

# Work Queue judgments settle through Card Writer and LeasedSettlement

Decided on 2026-12-20 in the #2016 grilling. Builds on [ADR 0193](0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md), [ADR 0209](0209-each-work-queue-item-runs-its-own-internal-topology.md), [ADR 0211](0211-evidence-for-a-work-queue-item.md), [ADR 0216](0216-return-held-work-before-failing-a-team.md), [ADR 0219](0219-the-server-never-calls-the-runner-while-a-database-transaction-is-open.md), [ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md), [ADR 0222](0222-a-card-s-team-state-has-one-writer.md), [ADR 0226](0226-aggregate-state-machines-own-transitions-and-runtimes-only-observe.md), [ADR 0227](0227-run-execution-state-machine-interventions-and-card-progress-ownership.md), [ADR 0228](0228-side-effect-approval-outage-and-distributed-protocol-state-machines.md), [ADR 0231](0231-database-locks-follow-a-typed-repository-wide-hierarchy.md) and [ADR 0232](0232-activation-scans-discover-candidates-read-only-and-sleep-until-due.md).

During live OCR rig verification (#1819), Work Queue `judge.rs` committed a 5-minute `judge_lease` before settlement—even for local no-I/O refusals such as `Snapshot::refusal()` or `goal == None`—and then failed to settle on transient SQLSTATE `55P03` refusals (1 ms `sweep::bounded` `lock_timeout` on `card_heads` or `NOWAIT` refusal on `lock_for_queue`). Because `apply_judgment` neither retried `55P03` nor released `judge_lease`, four consecutive judge generations stalled silently for over 20 minutes (#2002). A lateral audit across all leased workflows in `server` found matching `55P03` lease-leak and missing-retry defects in `registry/services/reference_documents.rs` (`agent_knowledge_extractions.claimed_until`) and `drives/index/staging.rs` (`drive_index_builds.lease_until`).

## Decisions

### 1. Unified `LeasedSettlement` abstraction (`server/src/database/leased_settlement.rs`)

Encapsulate every lease-then-work-then-settle workflow behind one shared `LeasedSettlement` unit enforcing four invariants:

1. **No-lease fast path for local / no-I/O outcomes**: Decisions that perform no external provider, Runner, or remote I/O (such as `Snapshot::refusal()` or `goal == None`) bypass lease acquisition completely and never commit a multi-minute lease.
2. **External I/O stays outside database transactions**: Lease acquisition, external work, and settlement commit run in separate stages, preserving ADR 0219 and ADR 0224 (#1823).
3. **Bounded transient retry on settlement**: Settlement commits retry transient database errors (`55P03`, `40P01`) with bounded jittered backoff before surfacing failure.
4. **Typed `ReleaseSafety` recheck on exhausted retries**: When settlement still fails with a transient database error after retries, `LeasedSettlement` invokes a mandatory database-backed safety check returning `ReleaseSafety`:
   - `ReleaseSafety::SafeToRelease`: Confirmed no paid external receipt or irreversible external side effect has occurred (for example, `SubnodeOperationReceipt` absent in DB under lock, extraction/staging result uncommitted, or purge step not yet mutating files). The wrapper explicitly releases (or shortens) the lease so a transient conflict cannot leak a multi-minute stall.
   - `ReleaseSafety::RetainLeaseForReconciliation`: A paid receipt or irreversible external side effect exists (for example, a committed `SubnodeOperationReceipt`, an in-flight model call ledger entry, or a started purge file-deletion step). The lease is retained so existing receipt replay and reconciliation rules prevent duplicate billing or concurrent mutation.

### 2. Align Work Queue judgment settlement with Card Writer (`card_judge_requests`)

Remove direct intra-Card lock contention between Work Queue judgment sweeps and Card team mutations by routing judgment application through the [Card Writer](0222-a-card-s-team-state-has-one-writer.md):

- **Append-only `card_judge_requests` handoff table**: Follows the same ownership, isolation and purge contract as `card_intervention_requests` in ADR 0227:
  - Workers only `INSERT` (never `UPDATE`/`DELETE`), with uniqueness on `(tenant, item_task_id, attempt_generation, receipt_key)`.
  - Stores `card_id` as a routing hint with **no FK to `card_heads`**, enforces `ENABLE` and `FORCE ROW LEVEL SECURITY`, and registers as `TenantOwned` for `tenant_purge`.
- **Handoff from `judge_lease` to Card Writer**:
  - Local no-I/O outcomes (`Snapshot::refusal()`, `goal == None`) skip `judge_lease` and submit directly to `card_judge_requests` (or Card Writer re-evaluation).
  - Model-judged candidates acquire `judge_lease` through `LeasedSettlement`, call the judge model outside any DB transaction, record `SubnodeOperationReceipt`, and `INSERT` the judgment request into `card_judge_requests`. Once `card_judge_requests` commits, Card Writer owns delivery and `judge_lease` is no longer needed to guard settlement; if the `INSERT` or pre-call path exhausts transient retries, `LeasedSettlement` evaluates `ReleaseSafety` by re-checking `SubnodeOperationReceipt` in DB.
- **Fair Card Writer scheduling across all four queues**:
  - Card Writer processes `settle_requests`, `card_effects`, `card_intervention_requests` and `card_judge_requests` under `CardHead::lock` using per-kind fair turns (round-robin / minimum per-kind quota within `TURN_REQUESTS` = 64 / `TURN_TIME` = 30 s) so a burst or repeated failure in one queue cannot starve the others.
- **Idempotency, staleness and failure handling**:
  - Card Writer validates `(item_task_id, attempt_generation)` under `CardHead::lock`. Requests for an already-advanced generation, terminal Item, or closed Card complete idempotently as obsolete.
  - Transient database errors retry with existing Card Writer backoff (50 ms–2 s) and a 60-second operator warning; non-transient failures mark `failed_at` after `GIVE_UP_AFTER = 3` attempts and retain the row for diagnosis.

### 3. Repository-wide migration across all leased workflows

Migrate every lease-then-settle workflow in `server` onto `LeasedSettlement` rather than leaving ad-hoc lease handling behind:

- Work Queue judgment (`identity/services/execution/conductor/work_queues/judge.rs`) — paired with `card_judge_requests` Card Writer integration.
- Reference Document extraction (`registry/services/reference_documents.rs`, `agent_knowledge_extractions.claimed_until`) — fixes missing `55P03`/`40P01` retries, premature wait-count consumption, and lease leak on fallback failure.
- Drive index staging (`drives/index/staging.rs`, `drive_index_builds.lease_until`) — fixes missing `55P03`/`40P01` retries around `FOR SHARE NOWAIT` publication and lease leak on failure paths.
- Memory engine jobs (`knowledge/repositories/engine_jobs.rs`) — replaces bespoke `settle_while_claimed` retry wrapper with `LeasedSettlement`.
- Remote memory journal and reads (`knowledge/repositories/remote_journal.rs`, `remote_memory_reads.rs`).
- Node and Tenant purge steps (`identity/services/node_purge.rs`, `tenant_purge.rs`) — preserving `RetainLeaseForReconciliation` whenever destructive file or row erasure has begun.
- Capability object transfers (`execution/repositories/capability_objects.rs`).

### 4. Complete #2016 stacked PR roadmap

After admin-merging the emergency point fixes (PR #1935 for #1932, PR #2006 for #2002, PR #2007 for #2001) into their respective bases, deliver #2016 as an 11-PR stack rooted on PR #1960 (`docs/issue-1934-state-machine-architecture`) and integrating the prerequisite fixes into the implementation base:

- **PR 0 (Docs / ADRs)**: ADRs 0231–0233 and `CONTEXT.md` update for **Card Writer**.
- **PR 1–4 (Pillar 1 — ADR 0231)**: `lock_order.rs` core + `static_checks.py` → `knowledge` → `execution`/`conductor` (ADR 0227 I-1..I-7) → remaining subsystems & strict static enforcement.
- **PR 5–6 (Pillar 2 — ADR 0232)**: `task_executions.wake_at` migration + `READ ONLY` Phase 1 + `placement_turn` move → `MIN(wake_at)` bounded sleep + sibling `SKIP LOCKED` sweep audit.
- **PR 7–10 (Pillar 3 — ADR 0233)**: `LeasedSettlement` core + contention harness → Work Queue `judge` × `card_judge_requests` Card Writer integration → `reference_documents` & `drives/index/staging` fixes → `engine_jobs`, `remote_journal`/`reads`, `node_purge`/`tenant_purge` & `capability_objects` unification.

## Considered Options

- **Keeping direct `CardHead::lock` writes in `judge.rs` wrapped only in `LeasedSettlement`.** Rejected: leaves Work Queue judgment sweeps competing directly against `sweep::bounded` (1 ms `lock_timeout`) and `lock_for_queue` (`NOWAIT`) instead of honoring ADR 0222's single-writer Card boundary.
- **Unconditionally releasing leases after `55P03` retry exhaustion.** Rejected: unsafe for paid model verdicts (`SubnodeOperationReceipt` committed) and started destructive purge steps, where releasing the lease would trigger duplicate billing or concurrent deletion.
- **Limiting `LeasedSettlement` to Work Queue `judge.rs` only.** Rejected: lateral audit confirmed identical `55P03` lease-leak defects in `reference_documents.rs` and `drives/index/staging.rs`, and keeping bespoke retry/release code per subsystem guarantees recurrence.

## Consequences

- `CONTEXT.md`'s **Card Writer** definition expands to include serialized Work Queue judgment applications alongside Settle Requests, stops and Interventions.
- No Work Queue judgment or sibling leased workflow can silently leak a multi-minute lease on transient lock contention when no paid receipt or irreversible side effect exists.
- Intra-Card `55P03` stalls between `judge.rs` and concurrent Card writers are eliminated by construction under Card Writer serialization.
