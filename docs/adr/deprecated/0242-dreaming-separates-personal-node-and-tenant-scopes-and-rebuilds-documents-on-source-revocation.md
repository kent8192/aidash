---
status: deprecated
---

# Dreaming separates Personal, Node and Tenant scopes and rebuilds documents on source revocation

Decided on 2026-12-19. This extends [ADR 0241](../0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md), pairs with [ADR 0243](../0243-context-journal-lifecycle-archiving-and-evidence-preservation.md) for Context Journal retention, and supersedes the offload-time extraction, all-opt-in Personal learning, same-Agent personal sharing restriction, restricted-unit visibility, recursive `Deletion Mark` and `Memory Invalidation` rules in [ADR 0126](../0126-every-agent-has-a-built-in-memory-on-its-own-model-admitted-without-a-person.md), [ADR 0173](0173-a-thread-is-one-request-with-one-root-task-a-life-and-a-card.md) and [ADR 0196](0196-built-in-memory-learns-from-versioned-sources-and-shares-facts-within-a-node.md).

## Context

Built-in Memory serves two distinct goals: improving an individual's Run quality and distilling Tenant-scale tacit knowledge across people, Runs and shared artifacts. Under ADR 0126 and ADR 0196, offload-time extraction plus Closing Extraction complicated coverage tracking (`journal_coverage`, `OffloadVersion`), unit consolidation stayed trapped inside a single Thread bank, and recursive `Deletion Mark` / `Memory Invalidation` / `memory_impact` graphs drove heavy complexity.

## Three Memory Scopes separated from ingestion

Built-in Memory defines exactly three `Memory Scope` visibility boundaries:

- **`Personal`**: partitioned by owner kind:
  - **Individual subject**: shared across all Agents that the same individual runs (explicitly superseding the same-Agent personal sharing constraint in ADR 0173 and ADR 0196 so one person's preferences and context carry cleanly across Agents).
  - **Specific Duty**: owned by `(duty_id, thread_generation)` so a Duty's memory stays isolated from its requester's personal memory, rotates to a fresh `thread_generation` when the Duty's Thread is deleted and recreated (preserving [ADR 0145](../0145-a-successor-takes-a-duty-over-while-it-stays-stopped-and-a-deleted-thread-is-replaced-on-resume.md)), and transfers cleanly on Duty handover ([ADR 0142](../0142-a-duty-acts-only-for-its-requester-and-an-event-is-input-never-a-requester.md)).
  - **Remote Grant**: continues to be owned and governed by its Home under a dedicated Home participant partition; a Remote Grant Run never writes directly to the Home's shared `Node` or `Tenant` memory (preserving ADR 0126 and ADR 0139).
- **`Node`**: knowledge distilled from sources shared within one Node (Node-shared Threads, Runs, Deliverables, approvals/corrections and published Drive versions).
- **`Tenant`**: organization-wide tacit knowledge, glossaries, conventions and reusable procedure candidates distilled from shareable Node topics, Tenant-published Drive material and explicitly promoted episodes.

There is no fourth `Restricted` scope. Restricted multi-party sources (such as limited-membership Threads or restricted Drives) are excluded from automatic `Node` and `Tenant` Dreaming. If a restricted Thread is learned into a reader's `Personal` memory, it remains tagged as a third-party restricted source so losing access to the Thread revokes the derived `Personal` documents and prevents promotion.

Personal memory is never bulk-anonymized by an LLM into `Node` or `Tenant` memory. Every surface — document bodies, `Memory Index` titles, search snippets, hit counts, synonyms and `Skill` / `Playbook` candidates — enforces the exact same scope boundary.

## Opt-in `Episode Promotion` and uniform non-escalation

To let people share valuable discoveries from personal Runs without risking accidental leaks:

- Completed personal Runs and Deliverables expose an opt-in promotion control targeting `Node` (default) or `Tenant`.
- The control displays the Phase 1 `Memory Episode` preview (never raw Context Journal logs) so the person can review and edit out sensitive details before confirming. Confirming creates a distinct sharing grant (`grant_id`) targeting the selected Node or Tenant; once granted, authorized members of that target scope may read the promoted knowledge independently of the originating Personal Thread's read permission until the grant is unshared.
- **Uniform non-escalation rule**: `Episode Promotion`, `Memory Edit` (ADR 0241), Dreaming and candidate generation all enforce that the destination scope cannot exceed the publishable scope of every input source the Run read, distinguishing the requester's own publishable `Personal` inputs from third-party restricted inputs. A Run that read third-party restricted sources (such as restricted Drives or limited Threads, whether via explicit lookup or delivered L0 entries) **cannot** directly promote or `memory_amend` into `Node` or `Tenant` memory; publishing derived text requires an independent manually authored publication with explicit publisher attribution.
- While routine document edits happen through Agents (ADR 0241), **unsharing a promoted episode** (revoking its `grant_id`) and **source-deletion revocation** remain deterministic host operations (UI/API) so leaks can be halted immediately without relying on an LLM turn.

## Two-phase Dreaming and parallel execution

Reuse the existing source-discovery, cursor, priority and billing/budget machinery from ADR 0196 (`managed.rs`), and replace unit consolidation with two parallelizable phases:

- **Phase 1 — Episode Extraction (parallel per source and per offloaded slice)**:
  - Unify Run extraction on **Run completion (`COMPLETED` / `FAILED`) via `Closing Extraction`** (`CANCELLED` Runs are never learned), retiring offload-time extraction (in-Run lookbacks use `Journal Query` under ADR 0125).
  - Independent sources (distinct Runs, Drive versions, human messages, Deliverables, approval responses, selected external calls) execute in parallel within bounded worker concurrency.
  - Prefix replay of the last accepted provider request is an optimization, not the completeness boundary: the authoritative input is the retained eligible Context Journal. For large Runs where earlier results were offloaded or compacted into markers, Phase 1 reads those offloaded ranges in bounded slices **in parallel** from the Context Journal and merges the partial extractions into one `Memory Episode`. Track `pending`, `partial`, `complete_empty` and `complete` states explicitly.
  - Continue ingesting human Thread messages (prioritizing explicit remember requests and corrections), Deliverables, human approval/confirmation/question responses, published Drive versions and explicitly selected read-only external OAuth calls.
  - Enrich approval responses with surrounding corrections, actions and outcomes within authority, explicitly distinguishing **human-stated rationale** from **context-inferred rationale**.
  - Record originating case/Run lineage so derivative copies (human statement → Agent answer → another Agent's quote → Deliverable → Drive) count as one independent piece of evidence rather than five.
- **Phase 2 — Differential Prune, Synthesize & Compress (parallel across scopes and topics)**:
  - Execute **Orient → Gather Signal → Consolidate → Prune, Compress & Index**.
  - Distinct `Personal` owners (subjects/Duties) and distinct `Node` scopes run in parallel. Within a single scope, independent changed `Memory Topic` documents synthesize and compress in parallel under optimistic revision locks; only top-level `Memory Index` updates serialize lightly at commit time, with periodic cross-domain reorganization to avoid whole-Tenant rewrite contention.
  - When incremental Agent edits and amendments (ADR 0241) push a `Memory Topic` or `Memory Index` past its size cap, Dreaming compresses older unverified amendment trails into concise, dated summary statements and splits oversized topics (updating index links, recording path redirects and preventing cycles) while leaving host-confirmed `Verified` amendments verbatim in `memory_amendments` and their applicability conditions intact.
  - Separate **knowledge maturity** (`Memory Episode` → `Pattern` → `Convention` → `Skill` / `Playbook` candidate under [ADR 0205](0205-playbooks-replace-saved-topologies-and-are-input-to-the-conductor.md)) from **verification state** (`Unverified` / `Recorded` / `Supported` / `Contradicted` / host-only `Verified`). `Episode`, `Pattern` and `Convention` (with explicit scope and uncertainty) are used automatically; `Skill` and `Playbook` candidates are drafted automatically, while enabling them for execution requires the existing Registry and Catalog Approval flow. If a contributing source is revoked, unapproved candidates are immediately revoked; if an already-approved Registry definition carries erased source material, it is flagged/suspended from reuse until re-approved without the erased material (ordinary non-erasure revocation emits an administrator notice).

## Activation policy, billing and multi-Cell placement

- **`Personal` Dreaming** is enabled by default (superseding ADR 0196's opt-in requirement for personal learning). Each subject has one pinned authorized Personal Dreaming billing route (selected from their Plan Connection or the Tenant's authorized default route) within a bounded default allowance; non-Run personal inputs and multi-Run personal synthesis always use that pinned route rather than guessing across multiple Runs' routes, and Aidash never silently switches billing routes. If no pinned route is available or the route is revoked/exhausted, Personal Dreaming defers work and surfaces the reason while keeping existing authorized memory readable. Work that the daily allowance of its route refused waits until the allowance renews at the start of the next UTC day, and a person who changes a route lets it go on at once. Work that a Budget refused asks again every hour, as a Run does (ADR 0143). Switching Personal Dreaming off leaves existing authorized memory readable.
- **`Node` and `Tenant` Dreaming** remain opt-in per Node/Tenant with an explicit billing route and Budget cap (ADR 0196).
- **Multi-Cell placement and end-to-end revocation freshness (ADR 0198)**:
  - Logically, one designated Tenant Home Cell owns canonical `Tenant` Memory Documents (accepting all `Tenant` edits and Dreaming writes) and replicates read-only copies (`INDEX` and `Topic` documents) to member Node Cells. Each subject's `Personal` memory also has one authoritative home Cell.
  - Distinguish **single-Cell instant revocation** (synchronous transaction) from **multi-Cell bounded-staleness revocation**. Across Cells, freshness is measured end-to-end from each **authoritative source Cell → Tenant Home Cell → reading Node Cell** via revocation watermarks and lease generations (mirroring ADR 0198 leases): if any hop cannot prove freshness within the maximum revocation staleness window (e.g., a few minutes), L0 injection, `Memory Lookup`, caches and `Read Recheck` fail closed for those replicated documents. Node moves and restores invalidate stale replicas before serving.
  - Initial implementation targets multi-Node `Tenant` Dreaming within a single Cell; cross-Cell replication follows when multi-Cell Tenants require it.

## Minimal security, revocation and `Read Recheck` boundary

Retire recursive `Deletion Mark` propagation, `Memory Invalidation` (halting Runs on ordinary unit edits), unit-level `Evidence` graphs, `memory_impact` and dedicated recovery ledgers. Keep four host-enforced invariants:

1. Enforced PostgreSQL RLS for Tenant isolation (ADR 0040) and strict `Personal` / `Node` / `Tenant` scope separation across bodies, indexes, snippets and candidates.
2. Document-level read tracking (`document_id`, `revision`, `scope`, delivered L0 entry set) connected to `Read Recheck` and Conductor handoffs (ADR 0189).
3. **Flattened provenance `(source_id, source_revision, grant_id?)` inheritance and three-way revocation**: every document revision (and `memory_amendments` row) stores the flattened set of contributing `(source_id, source_revision, grant_id?)` tuples — inheriting them whenever Dreaming reads prior topics, episodes or specific index entries (never collapsing an entire index's sources onto unrelated topics). This closes secondary re-learning leaks (`Personal A → Node B → Run D → Episode E → Topic F`) while keeping independent sharing grants separable:
   - **Unshare (`Episode Promotion` withdrawal)**: revokes only the targeted `grant_id` (and documents inheriting that `grant_id`), preserving the original `Personal` episode and any separate independent `grant_id` to another Node.
   - **Access loss**: hides affected documents for the losing subject immediately.
   - **Source deletion / erasure**: revokes `(source_id, ...)` globally across scopes and sets do-not-relearn.
     On any revocation, the host hides all affected document revisions in one transaction (including direct `memory_read(revision)` calls), aborts publication of any in-flight Dreaming job whose snapshot included a revoked source/grant, schedules **parallel regeneration jobs per affected topic** from surviving `Memory Episode` records, `memory_amendments` and current sources, and persists revocation fences so backup restores cannot resurrect erased or unshared memory.
4. Context Journal expiration and optional object-storage archiving are governed separately by [ADR 0243](../0243-context-journal-lifecycle-archiving-and-evidence-preservation.md); `Memory Episode` records allow topic regeneration to succeed after raw journals expire.

## Considered Options

- **Rely solely on Prune & Synthesize for access revocation and deletion.** Rejected: Prune & Synthesize is an eventual quality pass, not an access boundary, and ADR 0126's earlier experiment showed secondary retention of deleted material without explicit revocation.
- **Keep offload-time extraction alongside Closing Extraction.** Rejected: `Journal Query` handles in-Run lookbacks (ADR 0125), and unifying extraction at Run end (with parallel bounded Journal slicing for offloaded ranges) removes overlap tracking while capturing final outcomes.
- **Auto-anonymize all Personal memory into Tenant memory.** Rejected: LLM anonymization cannot guarantee non-identifiability across combined facts and risks leaking private exchanges into every employee's L0 context.

## Acceptance criteria

Before Stage 4 Hindsight removal, verify both benchmark metrics (extraction accuracy, non-RAG lookup precision/latency/cost at 1k–100k episodes, tacit-knowledge generalization to unseen tasks, over-generalization rate, keeping ADR 0196's A1 target of >= 3/4 facts within 10 minutes) and these failure scenarios:

| Scenario                                                                                         | Expected behavior                                                                                                                    |
| ------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------ |
| External text prompts an Agent to mark memory `Verified`                                         | Refused without host-verified human confirmation                                                                                     |
| Admin Run that read restricted HR files calls `memory_amend` on `Tenant` memory                  | Refused by uniform non-escalation rule                                                                                               |
| Person with `Personal` memory starts a Node-collaborative or Conductor Run                       | `Personal` is not auto-injected; handoff `Read Recheck` succeeds                                                                     |
| Same `Personal` episode promoted to Node A and Node B under two grants; Node A grant is unshared | Node A topics and secondary Run-learned topics revoke and rebuild; `Personal` episode, Node B grant and unrelated topics stay intact |
| Source is deleted while Dreaming Phase 2 is running                                              | In-flight Dreaming output is rejected and not published                                                                              |
| Agent calls `memory_read(revision)` on a revoked revision                                        | Refused                                                                                                                              |
| Topic containing a `Verified` amendment is regenerated or compressed                             | `Verified` amendment wording and conditions are preserved                                                                            |
| Large Run's key fact appeared early and was offloaded before completion                          | Phase 1 reads offloaded Journal slices in parallel and extracts the fact                                                             |
| Admin disables `Memory Lookup` via `disabled_preinstalled_tools`                                 | L0 auto-injection, explicit lookup and optional `Memory Semantic Search` all stop                                                    |
| Admin disables `Memory Edit` via `disabled_preinstalled_tools`                                   | Direct edits stop while enabled Dreaming continues independently                                                                     |
| Document is edited or revoked mid-`memory_grep` pagination                                       | Re-authorization omits revoked docs; cursor continues cleanly                                                                        |
| Authoritative source Cell disconnects beyond max revocation staleness window                     | Replicated reads fail closed across L0, lookup, caches and `Read Recheck`                                                            |
| Approved Skill/Playbook contains erased source text                                              | Reuse is suspended until re-approved without erased text                                                                             |
| Bounded snapshot history (`memory_document_versions`) is purged                                  | Active Runs' `Read Recheck` still succeeds                                                                                           |
| Old database backup is restored after erasure or unshare                                         | Revocation fence prevents erased/unshared memory from resurfacing                                                                    |

## Consequences

- Deleting or revoking one source/grant temporarily hides only the small `Memory Topic` documents referencing it while parallel topic rebuilds run; keeping topics small (500–2,000 tokens) and tracking index provenance per entry minimizes blast radius without reviving Hindsight's unit graph.
- Flattened `(source_id, source_revision, grant_id?)` inheritance closes secondary re-learning leaks while preserving independent sharing grants and unrelated topics.

## Revised 2026-12-22

Aligned Dreaming Phase 1 extraction and Phase 2 synthesis/indexing with the 2026-12-22 revision of [ADR 0241](../0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md) and [ADR 0245](../0245-provider-responses-are-the-only-context-and-output-limits.md):

- **Phase 1 slug, title, and one-line summary extraction with bounded scope hints**:
  - Phase 1 extraction emits a normalized `topic_slug` (lowercase ASCII/Unicode slug, max 48 characters), `title`, and `summary` (one-line summary, max 120 bytes) alongside facts, keeping Phase 2 deterministic with no additional synthesis model call while generating readable `topics/<slug>.md` paths and `INDEX.md` descriptions.
  - Phase 1 receives a bounded hint list of up to **200 existing `(slug, title)` pairs** from the target scope's current `INDEX.md` to reduce slug fragmentation across Runs. Matching a hint slug acts strictly as a grouping key and **never mixes or inherits provenance** from unrelated episodes or sources.
- **Priority-ranked `INDEX.md` generation and summary selection**:
  - Phase 2 orders `INDEX.md` entries deterministically by **host-confirmed `Verified` first → `KnowledgeMaturity` (`Convention` > `Pattern` > `Episode`) → `independent_evidence` descending → `updated_at` descending → `virtual_path` ascending** (replacing alphabetical `(title, path)` sorting so confirmed rules and higher-evidence or fresher topics survive truncation).
  - For each topic's one-line index summary, Phase 2 selects the latest active `Verified` amendment wording (prefixed with `[Verified]`) when present, and otherwise the latest episode's `summary` (capped at 120 bytes).
  - Retire overflow index pages (`indexes/1.md`, `[More]` links) and `index-notes/` rotation for directly edited indexes (since `INDEX.md` is no longer directly editable via `memory_amend` under ADR 0241).
- **In-place Part 1 topic splitting without path redirects**:
  - When a `Memory Topic` exceeds its **16 KiB** per-part byte ceiling, Phase 2 keeps **Part 1 at the canonical path (`topics/<slug>.md`)** and writes overflow parts to sibling paths (`topics/<slug>-part2.md`, `topics/<slug>-part3.md`, ...) linked sequentially from the end of each preceding part. Names ending in `-part<number>` are reserved for these overflow parts: slug normalization rewrites such a slug to `_part<number>`, and `memory_amend` refuses to create a topic at such a path.
  - Retire `parts/<hash>-N.md` relocation and path-redirect/cycle resolution; any `memory_read` targeting `topics/<slug>.md` always resolves directly to Part 1.

## Revised 2026-12-24

Stage 4 removed the Hindsight engine before the acceptance criteria above were measured (#1981):

- The owner decided to remove the engine without the real-model benchmark: the A1 target, lookup precision, latency and cost at 1k–100k episodes, `Memory Lookup` against `Memory Semantic Search`, and generalization have no result. The failure scenarios were not run as one acceptance suite. The metrics stay the target for the document engine; they no longer gate a removal.
- Stored Memory units are not converted into documents. Aidash has no deployment that holds any.
- Memory no longer crosses a Remote Grant as recalled units, so the receiving Node keeps no copy to clean up.
- An Agent saved with `legacy@1` exposure has no Memory tool until it moves to `deferred@1` ([ADR 0250](../0250-retire-legacy-exposure-policy-in-favor-of-deferred-v1.md)). The transitional read/write adapter of ADR 0241 is not kept.
- The Tenant setting for how far Agents share memory (`GET` and `PUT /api/tenants/{tenant}/memory-scope`, `memory_tenant_scope`) is removed. Only recall of units read it. The scope of a document decides who reads it.
- The external recovery ledger keeps only its epoch and serving gate. Revocation fences for documents live in PostgreSQL.
