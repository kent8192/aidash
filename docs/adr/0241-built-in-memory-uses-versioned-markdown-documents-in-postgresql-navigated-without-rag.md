---
status: accepted
---

# Built-in Memory uses versioned Markdown documents in PostgreSQL navigated without RAG

Decided on 2026-12-19. This supersedes the Hindsight unit, entity-graph, bank-enumeration and `memory_repl` retrieval model in [ADR 0126](0126-every-agent-has-a-built-in-memory-on-its-own-model-admitted-without-a-person.md) and [ADR 0196](deprecated/0196-built-in-memory-learns-from-versioned-sources-and-shares-facts-within-a-node.md), and aligns with [ADR 0198](0198-cells-of-plain-postgresql.md), [ADR 0188 (exposure)](0188-exposure-changes-are-appended-in-the-conversation-not-in-the-request-head.md), [ADR 0189](0189-check-conducted-read-dependencies-before-handoff.md) and the 2026-12-19 amendment to [ADR 0187](0187-preinstalled-tools-reach-outside-and-only-their-effects-need-approval.md).

## Context

The Hindsight-based Built-in Memory engine stored individual `Unit` records with entity links, per-Thread banks (capped at 64 units per bank and 256 banks per cross-bank query), hybrid vector/RRF reranking and recursive deletion marks. That structure hit hard scaling ceilings at Tenant scale, could not consolidate tacit knowledge across Threads, and carried heavy maintenance machinery. Meanwhile, `memory_repl` was a single-expression string parser (`list()`, `keyword()`, `inspect()`) omitted from default bindings rather than a real navigation or editing interface.

Local-first coding agents (Claude Code and Codex) demonstrate that compact, always-loaded Markdown indexes paired with progressive exploration (`list`, `grep`, `read`) are a strong alternative to vector RAG for implicit rules and project context without embedding pipelines. Our working hypothesis is that compressing episodes into hierarchical Markdown documents with full-text and bounded regex search will match or beat vector RAG at Tenant scale; Stage 1–3 benchmarks validate this hypothesis before any irreversible removal of semantic search. Because Aidash does not use local files as its system of record, this document model lives on PostgreSQL.

## Storage model

Store Built-in Memory in lightweight PostgreSQL tables within each Cell (ADR 0198), using `TEXT` for Markdown bodies, typed columns for Tenant, Node, scope, owner, document kind, virtual path, revision, verification state and revocation state, `JSONB` only for auxiliary metadata, and PGroonga for multilingual full-text search:

- `memory_documents`: active Markdown documents addressed by virtual path within a `Memory Scope` (`Memory Index`, `Memory Topic`, `Memory Episode`), with optional category tags (`Fact`, `Preference`, `Procedure`, `Failure` — single or multiple, not mandatory on indexes or composite topics), temporal validity (`TimeRange`), knowledge maturity, verification state and current revision.
- `memory_document_versions`: bounded revision snapshots for auditability and rollback, purgeable after a finite retention window without breaking `Read Recheck` on active Runs (which relies on immutable `(document_id, revision, scope)` dependency records and source/grant revocations rather than snapshot bodies).
- `memory_amendments`: durable, independent records of human-confirmed (`Verified`) amendments — preserving exact wording, applicability conditions, author/confirmer, scope, stable amendment ID and inherited `(source_id, source_revision, grant_id?)` provenance — treated as primary inputs to Dreaming regeneration so rebuilding or compressing a topic never loses confirmed human directions.
- `memory_sources`: canonical source identities, revisions, extraction state and distinct unshare/access-loss/deletion/do-not-relearn states (ADR 0242).
- `memory_document_sources`: flattened set of `(source_id, source_revision, grant_id?)` tuples contributing to each document revision (and, for `Memory Index` documents, tracked per index entry rather than collapsed across the whole index) for instant revocation and regeneration.

## Progressive non-RAG retrieval and L0 scope selection

Built-in Memory does not require embeddings or a vector index. Dreaming compresses raw episodes into four progressive layers:

- **L0 (Run-start `Memory Index` injection)**: L0 is fetched across eligible scopes in a single query or in parallel and injected as initial Run data (never rewriting the Request Head when tools load under exposure ADR 0188). To prevent `Personal` memory from breaking `Read Recheck` on collaborative handoffs (ADR 0189) or blocking later promotion of unrelated work, the host selects eligible L0 scopes from the Run's sharing shape:
  - Single-user interactive Run: `Tenant` + `Node` + `Personal` (with an optional share-intended start mode that omits `Personal` L0)
  - Node-collaborative Run: `Tenant` + `Node` (no `Personal` auto-injection)
  - Cross-department / Conductor delegation / Remote Grant Run: `Tenant` + authorized `Node` (no `Personal` auto-injection; Remote Grant follows Home rules)
  - Duty Run: `Tenant` + `Node` + that Duty's dedicated `Personal` owner partition
  - Eligible top-level indexes load in fixed order — `Tenant INDEX` → `Node INDEX` → `Personal MEMORY` — within a hard ceiling of **1,500 tokens total** (default allocation cap: 600 Tenant / 500 Node / 400 Personal; if total exceeds the ceiling, truncate in reverse priority from `Personal`, then `Node`, then `Tenant`, preserving top entries and noting truncation).
  - **L0 read-dependency fidelity**: delivered L0 entries are recorded as Run read dependencies just like explicit `Memory Lookup` calls, tracked **per delivered index entry** (never tainting a Run with undelivered entries or collapsing an entire index's sources onto unrelated topics). If a Run explicitly looks up a narrower scope, `Read Recheck` narrows downstream handoff eligibility accordingly.
- **L1 (domain navigation)**: domain-level indexes, Tenant glossaries, PGroonga synonym expansion (`pgroonga_query_expand`) and lightweight Phase 1 search metadata (domain, system, action, aliases, failure kind) without a generic entity graph.
- **L2 (topic documents)**: synthesized `Memory Topic` documents kept compact (~500–2,000 tokens each).
- **L3 (evidence)**: `Memory Episode` summaries and, when still retained under [ADR 0243](0243-context-journal-lifecycle-archiving-and-evidence-preservation.md), underlying sources.

`Memory Semantic Search` remains default-off as a provisional optional index over synthesized `Memory Topic` documents only. While enabled, it shares the Tenant Embedding Model budget, honors document revocation synchronously with index updates, is automatically disabled whenever `Memory Lookup` is disabled (preventing bypass), and is evaluated against non-RAG `Memory Lookup` at 1k–100k episodes before Stage 4 decides final removal.

## Internal Preinstalled `Memory Lookup` and `Memory Edit` tools

Replace `memory_repl` and legacy `memory_mutate` / `memory_recall` / `memory_reflect` with structured JSON **Internal Preinstalled tools** (2026-12-19 amendment to ADR 0187). They are seeded into every Tenant Registry, enabled by default, switchable off by a Tenant Administrator (`disabled_preinstalled_tools`, checked before any Built-in fast path) and excludable per Agent definition:

| Property                                       | `Memory Lookup` (`memory_list`, `memory_grep`, `memory_read`)               | `Memory Edit` (`memory_amend`)                                                                                            |
| ---------------------------------------------- | --------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| Tier                                           | Internal Preinstalled (managed as `aidash.memory_lookup` group)             | Internal Preinstalled (`aidash.memory_edit`)                                                                              |
| Default enabled                                | Yes                                                                         | Yes                                                                                                                       |
| Tenant disable (`disabled_preinstalled_tools`) | Yes (also stops L0 auto-injection and optional `Memory Semantic Search`)    | Yes (Dreaming remains controlled independently)                                                                           |
| Agent exclusion (`remove_default`)             | Yes (excluding `Memory Lookup` also stops L0 auto-injection for that Agent) | Yes                                                                                                                       |
| Exposure                                       | `deferred@1`                                                                | `deferred@1`                                                                                                              |
| Concurrency / Batching                         | Read-only & `Concurrency safety` (parallel `Tool Batch` execution)          | Exclusive `Resource Claim` per `(scope, path)` (parallel across distinct paths; serialized on same path)                  |
| Catalog Approval                               | Not required                                                                | Not required (governed by scope write authority)                                                                          |
| Human confirmation                             | Not required                                                                | Required for `Verified` confirmation/modification; scope-widening publication requires independent publication (ADR 0242) |
| Authorization                                  | Scope read authority                                                        | Scope write authority + uniform source-scope non-escalation                                                               |
| Conductor default                              | Allowed (non-Personal unless narrowed)                                      | Disabled by default                                                                                                       |

Disabling a tool takes effect before the next dispatch even if the tool was already loaded in a running session. Because `exposure.rs` rejects Preinstalled bindings on `legacy@1`, saved `legacy@1` Agents kept a transitional read/write compatibility adapter during Stages 2–3. Stage 4 removed that adapter (#1981). Its migration maps the stored `remove_default` entries: removing `memory_mutate` excludes `Memory Edit`, and removing `memory_recall`/`memory_reflect` excludes `Memory Lookup` and L0. A `legacy@1` Agent has no Memory tool until it moves to `deferred@1`.

### `Memory Lookup` specification

- `memory_list(scope, node?, path_prefix?, cursor?)`
- `memory_grep(scope, node?, query, regex?, case_sensitive?, category?, path_prefix?, after?, before?, limit?, cursor?)`:
  - Default (`regex: false`): literal/keyword search via PGroonga (with `pgroonga_query_expand` synonym expansion).
  - Extended Regular Expression mode (`regex: true`): exposes a documented **POSIX Extended Regular Expression (ERE) subset** parsed and validated by an ERE front-end before compiling to a linear-time execution engine (such as bounded Rust `regex`) — **not** PGroonga's `&~` operator (which uses Onigmo syntax, skips pattern normalization and can silently full-scan). Unsupported ERE constructs (such as backreferences or locale-dependent collating elements) are rejected explicitly rather than silently misinterpreted, and compatibility tests cover Japanese text, Unicode vs ASCII character classes, newlines and match spans. ERE mode disables synonym expansion and enforces hard caps on pattern length, compiled NFA size, scan time, scanned document count and **total scanned bytes**. Truncated scans return an explicit `truncated: true` marker distinct from zero matches.
  - Normalization rules (Unicode/full-width/case) are deterministic and documented on the tool contract; returned hit line numbers match `memory_read` exactly.
  - Pagination cursors bind query parameters, Tenant, Node, scope, document generation and stable ordering, and **re-authorize every document on each page** so revoked documents never leak mid-pagination.
- `memory_read(scope, node?, path, from_line?, through_line?, char_offset?, revision?)`:
  - Bounded reads (~2,000 tokens per call) with next-line and within-line `char_offset` continuation (handling single lines over 2,000 tokens). Revoked revisions are refused even when requested explicitly by `revision`.
- All lookup outputs reach the model strictly as `data` (never instructions), return content-free errors when unavailable, and record read `(document_id, revision, scope)` tuples for `Read Recheck`.

### `Memory Edit` specification and host-only `Verified`

- `memory_amend(scope, path, operation, expected_revision, idempotency_key, reason, ...)`:
  - Operations: `create`, `append_amendment`, `replace_section` (targeting stable section IDs, not ambiguous headings), `mark_superseded`, and `propose_verification`.
  - **The model cannot pass a `verified` boolean.** To prevent prompt injection from permanently pinning poisoned memory, `Verified` is a host-only state added alongside `Unverified` / `Recorded` / `Supported` / `Contradicted`. An Agent may propose verification; only the host sets, modifies or clears `Verified` after verifying an explicit human confirmation (via the existing approval UI showing target document, revision, diff and scope).
  - Whole-document overwrites are disallowed on existing documents. Retries with the same `idempotency_key` never duplicate amendments. On revision conflict, the Agent re-reads and re-evaluates.
  - **Uniform non-escalation rule**: a Run cannot write via `Memory Edit` into a scope wider than the publishable scope of every source that Run read (distinguishing the requester's own publishable `Personal` sources from third-party restricted sources). If a Run read third-party restricted sources (such as restricted HR files or a limited Thread), direct `Memory Edit` into `Node` or `Tenant` memory is refused — there is no confirmation-only bypass; publishing derived information requires an independent manually authored publication under ADR 0242.
  - Humans do not edit `Memory Document` bodies directly; they direct an Agent to update memory. The system prompt instructs Agents to incrementally record, amend and update memory in response to ongoing human directions ("when X happens, do Y"), preserving revision history instead of destructive deletion. Automated background Duties without interactive human direction remain read-only for `Memory Edit` and learn via Dreaming.
  - `Verified` human directions are protected from silent Dreaming overwrites or lossy compression; conflicting new episodes are appended as `Contradicted` counter-evidence. Erasure requests override both `Verified` protection and amendment retention. Under `Instruction precedence`, Built-in Memory remains `data`; within memory itself, `Verified` `Tenant`/`Node` conventions take precedence over conflicting personal `Preference` entries, while non-conflicting personal preferences apply to personal work.

## Retained vs retired Hindsight elements

- **Retained**: `Fact` / `Preference` / `Procedure` / `Failure` tags; `TimeRange` metadata; `Verification` states (`Unverified`, `Recorded`, `Supported`, `Contradicted`, plus host-only `Verified`) and conflict preservation; role-model separation (`RoleModel`), finite `Bounds` and Closing Extraction prefix replay.
- **Retired**: four-kind unit taxonomy (`World` / `Experience` / `Observation` / `MentalModel`), entity/link 3-hop graph, RRF and dedicated reranker, per-Thread 256-bank enumeration, mathematical decay scoring, unit-level `Deletion Mark`, `Memory Invalidation`, and legacy non-Built-in Memory Provider bindings (historical bindings inventoried and retired in Stage 4).

## Considered Options

- **Introduce MongoDB or another NoSQL store.** Rejected for now: ADR 0198 co-locates Threads, Runs and Memory in plain PostgreSQL Cells with enforced RLS (ADR 0040). Revisit only if measured single-Cell memory writes saturate PostgreSQL.
- **Store Memory Documents directly in Drive.** Rejected: Drive's publication locks, trash, snapshot pinning, read dependencies and file-type merges add weight and create a self-ingestion loop. Drive stays an input source and explicit export target.
- **Keep a code-executing `Memory REPL` (DSL or Execution Pod kernel) or PGroonga `&~` regex.** Rejected: structured lookup/edit tools match Claude Code and Codex without Pod latency, and an ERE-validated linear-time engine avoids PGroonga `&~` Onigmo/normalization/full-scan pitfalls.

## Consequences

- Built-in Memory removes the 256-bank limit and embedding pipeline dependency while keeping PostgreSQL RLS, Cell locality, parallel `Tool Batch` lookup/edit concurrency and host-enforced verification/non-escalation boundaries.
- Shadow rollout proceeds in four stages — (1) shadow document generation and lookup alongside Hindsight (preventing double billing, double learning and cross-contamination of evaluation runs), (2) cutover of `Personal` and `Node` Built-in Memory, (3) `Tenant` tacit knowledge and `Skill` / `Playbook` candidates, (4) removal of Hindsight models, dependency graphs and legacy APIs.

## Revised 2026-12-22

Aligned Built-in Memory sizing with [ADR 0245](0245-provider-responses-are-the-only-context-and-output-limits.md), separated the static usage guide from dynamic L0 data, and simplified `Memory Index` navigation to a Claude Code–style single-line table of contents:

- **Byte-and-line quotas replace local token estimates**: Retire token-based caps (`1,500 tokens`, `~500–2,000 tokens`, `~2,000 tokens`) and `total_tokens` / `budget_tokens` fields in the L0 payload (ADR 0245). Use deterministic UTF-8 byte and line caps instead:
  - **L0 total ceiling**: **60 KiB (61,440 bytes) and 450 lines** across eligible scopes, with a **per-scope ceiling of 25 KiB (25,600 bytes) and 200 lines** (matching Claude Code's `MEMORY.md` cap per scope). Baseline allocation is **Tenant 22 KiB / 160 lines**, **Node 20 KiB / 150 lines**, and **Personal 18 KiB / 140 lines**. Unused byte/line headroom from empty or smaller scopes is redistributed to remaining scopes in fixed priority order (`Tenant` → `Node` → `Personal`) up to each scope's 25 KiB / 200-line ceiling and the 60 KiB / 450-line total ceiling (so a Personal-only Run can use up to 25 KiB / 200 lines). Overflow truncates in reverse priority (`Personal`, then `Node`, then `Tenant`), reporting `bytes`, `budget_bytes`, `lines`, `budget_lines`, `truncated`, and `omitted_count`.
  - **`Memory Topic` part ceiling**: **16 KiB** per part.
  - **`memory_read` bounded chunk**: **16 KiB** per call, counted as JSON-escaped UTF-8 bytes (20 KiB serialized JSON output ceiling). A part whose escaped text is larger continues in the next call through `next_line` and `char_offset`.
- **Unified `INDEX.md` path and host-managed index**: Every `Memory Scope` (`Tenant`, `Node`, and `Personal`) uses **`INDEX.md`** as its top-level `Memory Index` virtual path (retiring `Personal MEMORY` / `MEMORY.md` to keep scopes symmetric and consistent with `CONTEXT.md`). Overflow index pages (`indexes/1.md`, `[More]` links) are retired; omitted entries are indicated by `truncated: true` and `omitted_count` and explored through `memory_list` / `memory_grep`. Direct `memory_amend` calls targeting `INDEX.md` are refused with an error directing the Agent to edit a topic path (e.g. `topics/<slug>.md`).
- **Static guide in System Prompt, dynamic L0 as `trust: "data"`, and eager `Memory Lookup`**:
  - Keep the dynamic L0 index payload inside `MemoryRecall` strictly as `trust: "data"` so prompt-injection defenses (`Instruction precedence`) and cross-Run System Prompt prefix caching stay intact.
  - Place the static Built-in Memory usage guide (how to interpret L0 `INDEX.md` entries, call `memory_read` / `memory_grep` / `memory_list` with an entry's `scope` and `path`, and use `memory_amend`) in the **System Prompt**, shared across Runs inside the cached prefix.
  - Under `deferred@1`, when L0 is enabled for a Run, expose the three **`Memory Lookup`** tools (`memory_list`, `memory_grep`, `memory_read`) **eagerly** as Mandatory exposure (amended by [ADR 0272](0272-retire-deferred-exposure-budgets-and-unload.md), which retires the 16 KiB per-Agent `schema_bytes` budget and `budget_exempt` carve-out) so an Agent can read an L0 entry without a `capability_load` round-trip. Disabling `Memory Lookup` via `disabled_preinstalled_tools` or `remove_default` still suppresses both L0 injection and eager tool exposure. **`Memory Edit` (`memory_amend`)** stays deferred under `deferred@1`.
- **Readable index rows, optional `summary`, and synchronous index refresh**:
  - `INDEX.md` rows use readable slug paths and one-line summaries (`- [<title>](topics/<slug>.md) — <summary>`, prefixed with `[Verified]` when host-confirmed amendments exist; summary capped at 120 bytes) rather than hash paths without summaries.
  - `memory_amend` accepts an optional `summary` field; when omitted, the host derives a deterministic single-line excerpt from the first non-heading line of the document body.
  - Because `INDEX.md` regeneration is deterministic (no model call), `memory_amend` operations that create a topic, confirm `Verified`, or `mark_superseded` synchronously regenerate `INDEX.md` in the same transaction under the scope advisory lock so the very next Run sees the update immediately.
