---
status: accepted
---

# Context Journals follow a five-state lifecycle with optional archiving and preserved execution evidence

Decided on 2026-12-19. This defines the retention, archiving, expiration and erasure lifecycle of `run_context_events` (Context Journals) independently of Built-in Memory ([ADR 0241](0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md), [ADR 0242](deprecated/0242-dreaming-separates-personal-node-and-tenant-scopes-and-rebuilds-documents-on-source-revocation.md)), while preserving execution evidence requirements in [ADR 0125](0125-compaction-offloads-to-the-context-journal-and-no-model-decides-what-is-kept.md), [ADR 0138](0138-research-is-no-longer-a-category-and-page-reading-is-an-ordinary-tool.md) (which superseded ADR 0046), [ADR 0197](deprecated/0197-subnode-journal.md) and [ADR 0211](deprecated/0211-evidence-for-a-work-queue-item.md).

## Context

`run_context_events` stores every original Run event as PostgreSQL `JSONB` with `ON DELETE CASCADE` to `runs` and no independent post-Run purge or archiving pipeline. Because Aidash runs plain PostgreSQL Cells (ADR 0198), retaining raw Context Journals indefinitely in PostgreSQL does not scale with enterprise adoption.

**Illustrative capacity model (unmeasured planning estimate, assuming 0.5–2 MB effective PostgreSQL storage per Run including tool outputs, JSONB/TOAST, indexes and WAL):**

- 100-person organization (~1,350 Runs/day, ~400k Runs/year): ~200–800 GB/year.
- 5,000-person enterprise (~80k Runs/day, ~24M Runs/year): ~12–48 TB/year.

By contrast, Dreaming Phase 1 `Memory Episode` summaries (~1–3 KB/Run) compress long-term memory inputs by roughly two to three orders of magnitude. However, simply deleting `run_context_events` rows after Dreaming would break unrelated execution invariants: Work Queue full-byte readback proofs (ADR 0211), active Subnode Journal references, provider activity displays (`execution/models/context_journal.rs`), `Journal Query` distinction between "expired" and "no matches", and `context_journal.rs` sequence tracking (`MAX(seq)`), which could re-insert events from `run.context` if all rows disappeared.

## Five-state Context Journal lifecycle

Track each Run's Context Journal state, extraction outcome and final committed `last_seq` independently of `run_context_events` rows:

| State      | Guarantees and allowed transitions                                                                                                                                                                                                                                                                   |
| ---------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Active`   | Raw events retained in PostgreSQL. Never eligible for TTL expiration while the Run is active, paused or resumable.                                                                                                                                                                                   |
| `Closed`   | Terminal Run (`COMPLETED`, `FAILED`, `CANCELLED`). Raw events stay in PostgreSQL during Dreaming Phase 1 extraction (when eligible), Work Queue / Subnode evidence finalization and a short debugging grace period (default 7–14 days, bounded by a hard TTL unless mandatory archiving is pending). |
| `Archived` | Optional tier for Tenants with audit/compliance needs. Raw events are compressed into object storage, integrity-verified (digest/size), and then removed from PostgreSQL. Readable on demand under current authority, revocation and erasure rules until `Retention Rules` expire the archive.       |
| `Expired`  | Raw events are no longer retrievable. Independent metadata (`last_seq`, `journal_state`, extraction outcome, finalized Work Queue/Deliverable proofs, minimal provider-activity summary if retained and `Memory Episode` records) remain intact.                                                     |
| `Erased`   | Triggered by explicit erasure requests (e.g., personal-data deletion). Removes raw events, archives, `run.context` projections, cached wire requests and derived memory/versions containing the erased data, and blocks re-insertion or re-learning.                                                 |

## Mandatory safety invariants and parallel execution

1. **Protect active and dependent work**: Active, paused and resumable Runs are exempt from expiration. Ranges referenced by unfinished Subnodes or unsettled Work Queue items (ADR 0211 full-byte readback verification) cannot expire until their verification evidence is finalized and persisted independently of `run_context_events`.
2. **Preserve `last_seq` independently**: Persist the Run's highest committed `seq` and terminal journal state outside `run_context_events` so any late save path never mistakes an expired/empty table for an empty journal and re-inserts events from `run.context`.
3. **Distinguish extraction-not-applicable from extraction-failed**: Record `not_applicable` for `CANCELLED` Runs or Runs where Dreaming is disabled, separately from `unextracted_expired` when Phase 1 Dreaming fails repeatedly until hard TTL.
4. **Mandatory archive takes precedence over hard TTL deletion**: When a Tenant requires archiving, PostgreSQL rows are **never** silently deleted before compressed archive upload and digest verification succeed; persistent archive failure raises operational alerts and retries under backoff rather than violating audit retention.
5. **Provider activity and `Journal Query` behavior after expiration**: Either persist the minimal provider-activity summary outside `run_context_events` before expiration or return an explicit `journal_expired` indicator (never a silent empty list). Likewise, `Journal Query`, `journal_search` and `journal_read` return a typed `journal_expired` status on `Expired` / `Erased` journals rather than zero matches.
6. **Erasure precedence on active or unsettled work**: If an `Erased` request arrives while a Run is active or before dependent proofs finalize, execute in strict order: (a) immediately revoke read access, (b) stop or invalidate dependent active Runs/Subnodes/unsettled items, (c) invalidate or redact/anonymize dependent evidence records that would otherwise expose erased data, and (d) purge raw events, archives, `run.context`, retained wire requests and derived memory/versions.
7. **Separate capacity expiration from erasure**: Capacity reduction (`Closed` → `Archived` / `Expired`) frees PostgreSQL space while preserving finalized proofs and `Memory Episode` records. Data erasure (`Erased`) is an independent compliance operation.
8. **Parallel archiving and fair-share pruning**: Run-level compression, object-storage upload and digest verification execute in parallel across workers; PostgreSQL deletion runs in bounded parallel small batches governed by `Database fair share` so pruning never starves foreground Runs.

## Considered Options

- **Keep raw Context Journals in PostgreSQL for the lifetime of every Run.** Rejected: unsustainable PostgreSQL Cell growth for mid-size and enterprise Tenants (ADR 0198).
- **Delete `run_context_events` immediately upon Dreaming completion with no state machine or archive option.** Rejected: breaks Work Queue evidence verification (ADR 0211), unfinished Subnodes, provider activity views, post-Run debugging and sequence-monotonicity checks, and leaves audit-regulated Tenants with no retention path.
- **Treat `Memory Episode` as a replacement for Work Queue execution proofs.** Rejected: an LLM summary cannot prove byte-exact file reading; execution proofs must be finalized deterministically before expiration.

## Consequences

- During implementation, `docs/protocol.md` (which currently describes Context Journals as deleted only with their Run) and `Retention Rules` will be updated to reflect this five-state lifecycle.
- Storage growth in PostgreSQL Cells shifts from unbounded raw tool outputs to bounded active/grace-window journals plus compact `Memory Episode` and `Memory Topic` records (which remain subject to Dreaming pruning and Tenant storage budgets).
- Acceptance tests must verify: Work Queue proof validation after journal expiration, `Journal Query` and provider activity returning `journal_expired` (not silent empty results), no `run.context` re-insertion after deletion, mandatory archive retry without silent deletion on storage failure, ordered `Erased` handling on active/unsettled work, and archive revocation/erasure enforcement.
