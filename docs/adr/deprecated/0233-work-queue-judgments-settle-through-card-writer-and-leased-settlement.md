---
status: deprecated
---

# Work Queue judgments settle through Card Writer and LeasedSettlement

Decided on 2026-12-20 in the #2016 grilling and revised after advisor review and PR #2032 feedback. Builds on [ADR 0193](0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md), [ADR 0209](0209-each-work-queue-item-runs-its-own-internal-topology.md), [ADR 0211](0211-evidence-for-a-work-queue-item.md), [ADR 0216](../0216-return-held-work-before-failing-a-team.md), [ADR 0219](../0219-the-server-never-calls-the-runner-while-a-database-transaction-is-open.md), [ADR 0220](../0220-local-transactions-have-one-owner-and-publish-events-at-commit.md), [ADR 0222](0222-a-card-s-team-state-has-one-writer.md), [ADR 0226](../0226-aggregate-state-machines-own-transitions-and-runtimes-only-observe.md), [ADR 0227](0227-run-execution-state-machine-interventions-and-card-progress-ownership.md), [ADR 0228](../0228-side-effect-approval-outage-and-distributed-protocol-state-machines.md), [ADR 0256](../0256-database-locks-follow-a-typed-repository-wide-hierarchy.md) and [ADR 0257](../0257-activation-scans-discover-candidates-read-only-and-sleep-until-due.md).

During live OCR rig verification (#1819), Work Queue `judge.rs` committed a 5-minute `judge_lease` before settlement—even for local no-I/O refusals such as `Snapshot::refusal()` or `goal == None`—and then failed to settle on transient SQLSTATE `55P03` refusals (1 ms `sweep::bounded` `lock_timeout` on `card_heads` or `NOWAIT` refusal on `lock_for_queue`). Because `apply_judgment` neither retried `55P03` nor recovered unpaid leases, four consecutive judge generations stalled silently for over 20 minutes (#2002). Review of PR #2006 and PR #2032 also surfaced a critical safety invariant: **an absent `SubnodeOperationReceipt` is NOT proof that no paid provider call occurred**, because a transient DB failure after provider response and before receipt commit leaves no receipt in PostgreSQL; releasing the lease (or letting `judge_until` naturally expire and increment `judge_generation`) would trigger a second paid provider call.

## Decisions

### 1. Core safety invariant: separate worker lease ownership from external-effect replay eligibility

Never use receipt absence or natural lease expiry as permission to re-dispatch a paid or irreversible external action (preserving ADR 0220's uncertain-outcome rules and ADR 0226–0228):

> **An attempt may be released as unexecuted (`ReleaseSafety::SafeToRelease`) ONLY when durable pre-dispatch state proves the attempt was never dispatched AND atomically revokes future dispatch authority for that attempt.**

Model every paid or side-effecting leased attempt through explicit durable states:

| Durable state                         | Lease / worker ownership                                                       | External re-dispatch                                         |
| ------------------------------------- | ------------------------------------------------------------------------------ | ------------------------------------------------------------ |
| `Reserved / Never dispatched`         | May release with generation fence (atomically revoking dispatch authorization) | Allowed only under a new reservation after fenced revocation |
| `Dispatch authorized`                 | Retain and reconcile against the same attempt                                  | Forbidden                                                    |
| `Dispatched / Outcome unknown`        | Retain and reconcile against the same attempt (even past `lease_until`)        | Forbidden                                                    |
| `Response obtained / Receipt pending` | Retry saving the same result under the same attempt                            | Forbidden                                                    |
| `Receipt committed`                   | Replay committed receipt                                                       | Forbidden                                                    |
| `Handoff committed`                   | Card Writer owns delivery (`card_judge_requests`)                              | Forbidden                                                    |
| `Applied / Obsolete`                  | Settled with business state                                                    | Only a genuinely new business judgment may start             |

- **Close all three re-dispatch windows for Work Queue Judge**:
  1. Immediate cleanup after transient failure checks durable pre-dispatch proof (`start_auxiliary` / dispatch authorization state), never mere absence of `SubnodeOperationReceipt`.
  2. Natural `judge_until` expiry in `next_judge_candidate()` and `topology/journal/queues.rs` must NOT reopen or increment `judge_generation` for an attempt whose durable dispatch state is authorized, dispatched, or outcome-unknown.
  3. Re-entering the same `judge_generation` must NOT allocate a fresh physical attempt UUID when a prior physical attempt already exists.
  4. If a provider does not support outcome inquiry and the process crashes between provider response and DB commit, forbid automatic re-dispatch rather than double-billing. The sweep records the expired generation as an unknown outcome and puts the item on a **Judgment Hold** (ADR 0238), which frees its slot for its siblings. An operator who has the provider's own record ends the hold with `judge-dispatch-recovery` (amended 2026-12-23: this replaces an Intervention). Intentional retries of malformed model JSON remain explicitly distinguished from crash/contention recovery.

**Ledgered model calls keep their bounded automatic retry** (amended 2026-12-23, #2016 review). The memory engine jobs, the embedding attempts and the remote memory journal record each provider call in an attempt ledger before it is sent (ADR 0057, ADR 0224). For these calls a crash after dispatch does not need an Intervention:

- Such a call has no effect outside the ledger except its cost. Repeating it can cost once more; it cannot apply anything twice, because the operation's identity decides what is published.
- The attempt whose answer was lost stays recorded with an unknown outcome: `UNCERTAIN` in the remote memory journal, `uncertain` for an embedding, and still `pending`, past its call limit and without an answer, for a memory model call. It is never rewritten as unsent, and its charge keeps counting in the operation's durable totals.
- The retry is a new attempt of the same operation and counts against its limit. A spent limit ends in the states ADR 0057 names, not in another call.

The table and the re-dispatch rules above stay in force for the Work Queue Judge and for every effect outside a ledger.

### 2. Shared `LeasedSettlement` abstraction (`server/src/database/leased_settlement.rs`)

Scope `LeasedSettlement` to the genuinely shared infrastructure responsibilities—**bounded transient DB retries, single absolute wall-clock deadline, generation/fence verification, durable release/reconciliation hooks, and telemetry**—while preserving each workflow's domain-specific side-effect and billing invariants:

1. **No-lease fast path for strictly local / no-I/O paths**: Decisions that perform no external provider, Runner, or remote I/O (after separating external evidence collection from paid judgment) never commit a multi-minute lease.
2. **Single absolute wall-clock deadline across retries and locks**: Track one absolute deadline for each short settlement retry pass (e.g. 200 ms). Because PostgreSQL applies `lock_timeout` **per lock acquisition**, recompute `lock_timeout` from remaining time before every lock acquisition (e.g., `CardHead` and `Thread` separately), never start a new attempt once remaining time is zero, and guarantee clean rollback or connection disposal on timeout. Distinguish confirmed rollback from lost commit replies via request identity and receipts (ADR 0220). The deadline decides whether COMMIT is sent: once the time is over it is not. The answer to a COMMIT or ROLLBACK that was sent gets its own time, at least 5 seconds and never more than the pool's own limit, because on a loaded database an answer takes longer than a settlement budget, and an unknown outcome costs more than the wait. Only a COMMIT not answered in that time has an unknown outcome. A ROLLBACK not answered in that time is reported as unconfirmed, because its locks may still be held (ADR 0234). Keep short worker retry budgets separate from Card Writer's long-lived durable delivery obligation.
3. **Durable unpaid-release reconciliation**: Do not rely solely on a one-shot best-effort cleanup that gives up if `CardHead` stays busy past the retry budget. Persist generation-fenced reservation state from reservation time so a proven-never-dispatched reservation whose immediate release hits `55P03` is promptly reconciled and released by the next sweep once `CardHead` unlocks—without ever releasing a newer generation or a dispatched attempt.
4. **Mandatory acceptance test**: Inject a transient DB refusal on the receipt-save transaction **after** a Stub Provider returns a response through the normal Judge entry point, then run sweeps, lease expiry, and restart; verify at most one provider call, at most one debit, and deterministic settlement (plus prompt recovery for genuinely never-dispatched refusals).

### 3. Align Work Queue judgment application with Card Writer (`card_judge_requests`)

Route Work Queue judgment **application** (distinct from external provider dispatch) through the [Card Writer](0222-a-card-s-team-state-has-one-writer.md):

- **Atomic Receipt + Handoff commit**:
  1. Confirm eligible item and generation under Card Writer authority.
  2. Commit durable pre-dispatch authorization (`start_auxiliary` / attempt fence).
  3. Call the judge provider outside any database transaction (ADR 0219, ADR 0224).
  4. In **one atomic database transaction**, persist usage, spend, `SubnodeOperationReceipt`, and `INSERT` into append-only `card_judge_requests` (eliminating any crash window between receipt commit and handoff; if split for any reason, Card Writer/sweep must reconstruct missing handoffs from committed receipts).
  5. Card Writer validates all existing `matches_snapshot()` and `apply_judgment_once()` preconditions under `CardHead::lock` (item `attempt_id`, `judge_generation`, revision, phase, Goal, evidence fingerprint, participants, and slot re-admission—never weakening checks to generation + terminal status alone) and commits business state + request completion atomically.
- **Schema and uniqueness invariants for `card_judge_requests`**:
  - Follows ADR 0227's `card_intervention_requests` rules: append-only (`INSERT` only by workers), `card_id` stored as a routing hint with **no FK to `card_heads`**, `ENABLE` and `FORCE ROW LEVEL SECURITY`, registered as `TenantOwned` for `tenant_purge`.
  - Uniquely identifies `(tenant, item_task_id, item_attempt_id, judge_generation)` (distinct from `receipt_key`, preventing duplicate inserts under different keys; local no-receipt judgments carry a deterministic non-NULL logical judgment identifier).
  - Once a handoff is committed and pending application, no subsequent judge sweep may re-reserve that item.
  - Non-transient `failed_at` (after `GIVE_UP_AFTER = 3`) on a paid judgment must never be silently abandoned: retain the row and route to explicit redelivery or Intervention.
  - A request whose Card has closed is **discarded**: the Card Writer marks it failed with the reason, routes no Intervention, and counts it in `aidash_card_judge_requests_discarded_total`. A closed Card has no slot left to settle and nobody to ask. The row, its receipt and its spend stay.
  - A failed judgment that never reached a provider (a local refusal) may be handed over again under the same logical identity. A paid one still blocks its generation. Each such hand-over raises the row's `delivery` number, and the Card Writer applies, completes or fails only the delivery it read: one that stalled with the earlier judgment changes nothing for the later one.
  - A provider or Broker that refuses the evidence for its size has answered. The refusal is recorded as the outcome and puts the item on a Judgment Hold; the same evidence is not sent again by itself.
- **Fair Card Writer scheduling across all four queues**:
  - Within `TURN_REQUESTS` = 64 / `TURN_TIME` = 30 s, Card Writer bounds **both attempts and successes** per kind across `settle_requests`, `card_effects`, `card_intervention_requests`, and `card_judge_requests`, advances other kinds while a failing kind is in backoff, rotates the starting kind across turns, adds fair cursors across Cards (fixing `waiting()`'s unordered `LIMIT 100` and sequential sweep), passes over a judgment that waits for a slot or meets a temporary failure, and an Intervention nobody can receive yet, so that they never hide those behind them, carries what it passed over to its next turn, and starts again at the front once it reached the end of the queue (each try settles a request or passes over one, so a pass takes at most one turn per queued request, and a request that keeps failing cannot keep the waiting ones aside), preserves the 60-second slow-warning clock across 30-second turns, and re-verifies causal ordering across Stop, Settle, Intervention and Judge.
  - The Intervention turn serves both the `card_intervention_requests` and the paid judge requests that failed for good, because both ask a person (amended 2026-12-23).

### 4. Scoped rollout across leased workflows (respecting workflow-specific safety boundaries)

Do **not** force workflows with incompatible lock/exclusivity invariants into an identical transaction boundary:

- **Work Queue Judge (`work_queues/judge.rs`)**: `LeasedSettlement` + `card_judge_requests` Card Writer integration (PR 8).
- **Reference Document extraction (`registry/services/reference_documents.rs`)**: Migrate to `LeasedSettlement`, separating transient DB contention retries from business extraction failure `waits` consumption (`storage_unavailable`) while preserving renewal and claim fencing (PR 9). Each claim has an identity, `claim_id`, that the worker draws before it claims. It survives the end of the lease, and a cancellation, a retry or a new claim replaces it. Renewals and saves match it, and a claim whose COMMIT got no answer is looked up by it, so a slow COMMIT costs no wait. A worker keeps an extracted result and its claim until the result is saved; it still saves it after its claim lapsed, unless another worker has taken the extraction again. Only a worker that stopped costs a wait.
- **Drive index staging (`drives/index/staging.rs`, `drives/index.rs`)**: Preserve existing `claim.release()` paths; migrate publication `NOWAIT` retries, release-failure recovery, and reuse of already-paid partial embedding ledgers onto `LeasedSettlement`—never releasing or discarding paid/partial external work solely because a staging/publication record failed to commit (PR 9).
- **Memory engine jobs (`knowledge/repositories/engine_jobs.rs`), remote memory (`remote_journal.rs`, `remote_memory_reads.rs`), and capability object transfers (`execution/repositories/capability_objects.rs`)**: Adopt `LeasedSettlement` retry, deadline, and fencing utilities while keeping each workflow's exact claim, attempt ledger, re-authorization, and quota invariants (PR 10).
- **External deletion** goes through the deletion fence of [ADR 0255](../0255-keep-blob-io-outside-transactions-and-materialize-checkpoint-trees-asynchronously.md) (`core_blob_deletions`, storage generations, isolated tasks). `LeasedSettlement` adds no second mechanism beside it.
- **Fold workers and the Materialization worker (ADR 0255) keep their own claims** (decided 2026-12-23). `LeasedSettlement` exists for work whose outcome cannot be produced again: the paid or external call must not run twice, so its result has to outlive a refused save. A Fold and a materialization only read and write blobs named by their digests. Running one again gives the same trees and costs no money. Their claims already carry a token and a generation that the recording transaction checks, a busy save leaves the claim to the next pass, and a worker that lost its claim changes nothing. A second lease around them would add a deadline and a state to recover without preventing anything.
- **Node and Tenant Purge (`identity/services/node_purge.rs`, `tenant_purge.rs`) — explicitly excluded from mechanical `LeasedSettlement` migration**: Both intentionally hold deletion-row exclusivity against concurrent Restore during irreversible erasure to prevent data loss. Do not move purge erasure outside transactions until a dedicated durable Restore-exclusion protocol is designed and verified independently. For Tenant Purge, #2015 added that protocol for the steps that call an external service: the purge holds its own durable lease, a restore is refused while that lease runs, and those calls run with no transaction open. The database erasure itself keeps the row lock.

### 5. Complete #2016 stacked PR roadmap

Prerequisite review fixes on PR #1910 (`fix/issue-1823-recall-outside-transactions`, containing #1935) and PR #1926 (`fix/issue-1847-scratch-heartbeats`, containing #2006 and #2007) land first and are forward-integrated before PR 1:

- **PR 0 (Docs / ADRs — PR #2032)**: ADRs 0233, 0256 and 0257 and `CONTEXT.md` update for **Card Writer** (base: PR #1960 `docs/issue-1934-state-machine-architecture`).
- **PR 1–4 (Pillar 1 — ADR 0256)**: Empirical lock-edge audit & `lock_order.rs` core (`poison::Remembering` tracker, savepoints, 4 modes, rollback-only, `static_checks.py`) → `knowledge` → `execution`/`conductor` (Card Writer unified order, `tasks -> task_executions -> subnodes`) → remaining subsystems & strict static enforcement.
- **PR 5–6 (Pillar 2 — ADR 0257)**: `wake_kind`/`next_wake_at` schema + producer contract + `READ ONLY` Phase 1 + Tenant/Space placement admission boundary → bounded sleep + lost-wakeup-safe `Notify` + independent-cursor 60 s audit + sibling `SKIP LOCKED` sweep audit.
- **PR 7–10 (Pillar 3 — ADR 0233)**: `LeasedSettlement` core (pre-dispatch proof, absolute deadline, durable reconciliation, contention harness) → `card_judge_requests` + Work Queue `judge.rs` Card Writer integration + fair 4-queue/cross-Card scheduling → `reference_documents` & `drives/index/staging` fixes → `engine_jobs`, `remote_journal`/`reads`, and `capability_objects` unification (with `node_purge`/`tenant_purge` kept separate pending dedicated Restore-exclusion design).

## Considered Options

- **Treating absent `SubnodeOperationReceipt` as `SafeToRelease`.** Rejected (PR #2006 P1 / PR #2032 P1): permits double billing whenever a transient DB failure occurs after provider response and before receipt commit, and natural `judge_until` expiry still reopens paid work unless dispatch state is tracked independently.
- **Mechanically migrating `node_purge` / `tenant_purge` onto transaction-free `LeasedSettlement`.** Rejected: breaks Restore exclusion during irreversible deletion and risks data loss.
- **Keeping direct `CardHead::lock` writes in `judge.rs` without Card Writer handoff.** Rejected: leaves intra-Card contention against `sweep::bounded` (1 ms `lock_timeout`) and `lock_for_queue NOWAIT` unaddressed.

## Consequences

- `CONTEXT.md`'s **Card Writer** definition clarifies that Card Writer owns serialized **application** of Work Queue judgment outcomes (while external model dispatch remains outside Card Writer and database transactions).
- Paid or irreversible external work can never be silently re-dispatched by immediate cleanup, natural lease expiry, or generation reuse after a transient database failure.
- Intra-Card `55P03` stalls between `judge.rs` and concurrent Card writers are eliminated under fair 4-queue Card Writer serialization.
