---
status: deprecated
---

# Dreaming Memory Reconciliation uses staged verification and provenance-bearing Fact Supersession

Decided on 2026-12-22. This extends [ADR 0241](../0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md) and [ADR 0242](0242-dreaming-separates-personal-node-and-tenant-scopes-and-rebuilds-documents-on-source-revocation.md), and aligns with [ADR 0243](../0243-context-journal-lifecycle-archiving-and-evidence-preservation.md) and [ADR 0224](../0224-the-server-never-calls-a-model-or-embedding-provider-while-a-database-transaction-is-open.md).

## Context

Under ADR 0241 and ADR 0242, Dreaming Phase 2 synthesizes `Memory Topic` documents deterministically without calling a model. Contradiction checks compare episodes only against host-confirmed `Verified` amendments using a narrow string heuristic (`k=v` and English negation stripping), and deduplication matches exact text only. As a result, `Episode Fact` records that contradict or paraphrase each other accumulate side by side in `Memory Topic` documents until an interactive Agent manually runs `memory_amend(..., mark_superseded)`, while paraphrased independent confirmations never mature into `Pattern` or `Convention` status.

At the same time, letting an LLM freely rewrite `Memory Topic` prose, mutate `Memory Episode` records, or run synchronously inside deterministic rebuild/unshare sweeps breaks ADR 0242's deterministic rebuild-on-revocation invariant, risks silently dropping still-valid exception clauses during partial updates, and couples unshare/revocation latency to external model providers.

## Decisions

### 1. Stable `Episode Fact` identity, `effective_at`, and eligibility

- Phase 1 assigns every structured `Episode Fact` a host-deterministic `fact_id` derived from `(source_id, source_revision, scope, ordinal, text)` (the text keeps verdicts apart when a partial source is extracted again), alongside its canonical source timestamp `effective_at` (the source's own committed/published time rather than extraction `learned_at`, so `historical_drive_versions` ingested later cannot outrank newer versions), `source_kind`, `canonical_source_key` (stable across versions of the same Drive file series or canonical source), and `origin_node` when known.
- Automatic `Memory Reconciliation` evaluates **only structured `Episode Fact` records with a host-issued `fact_id`**. Unstructured legacy episodes without `facts`, promoted edited Markdown episodes (`Episode Promotion`), manual topic edit trails, standalone topic lines, and `Verified` `memory_amendments` are excluded from automatic supersession (never winner or loser).
- Every resolved outcome is persisted as an independent `Fact Supersession` record naming the winning and superseded `fact_id` values, verdict kind (`Supersede` or `Duplicate`), typed `ReasonCode` (never free-text rationale, preventing Erasure text leaks), stage reached, confidence, and `shadow` flag. `Memory Episode` bodies remain immutable.
- Automatic resolution is restricted to **complete replacement (`Supersede`)** and **semantic equivalence (`Duplicate`)**. Partial revisions where the older `Episode Fact` retains still-valid exception or applicability conditions are left `Unresolved` (both facts remain in the `Memory Topic`).
- Enforced (`shadow = false`) superseded `Episode Fact` records are excluded from `Memory Topic` default bodies (keeping the 2,000-byte topic budget focused on current knowledge). Audit and management APIs expose supersession history and allow a person to **Undo** a supersession, which marks the verdict undone, installs a **fact-level Undo pin** (`keep this fact`, protecting it even against future paraphrased rivals), clears the loser episode's synthesis watermark, and immediately rebuilds the affected `Memory Topic` deterministically.

### 2. Preserve `Verified` protection (ADR 0241)

- `Memory Reconciliation` never automatically supersedes a host-confirmed `Verified` record in `memory_amendments`.
- When reconciliation finds high-confidence contradiction between an eligible `Episode Fact` and a `Verified` amendment (identified by stable `amendment_id`), it persists a structured `Contradicted` counter-evidence row referencing `(amendment_id, fact_id, reason_code, stage, confidence)` for human review and acknowledgement via the reconciliation API.

### 3. Strict separation from deterministic Phase 2 rebuilds and two-stage v1 verification

- **Deterministic Phase 2 (`phase2::sweep` / `phase2::sweep_tenant`) makes zero model calls.** Unshare, revocation, Episode Promotion, and Undo rebuilds remain fast, deterministic, and independent of provider availability or budgets.
- **`Memory Reconciliation` executes as an independent asynchronous worker pass** following ADR 0224 (Read → external model Call outside DB transactions → fenced Write):
  - **Acting principal and route**: `Personal` uses the subject's pinned route; `Node` and `Tenant` record `configured_by` on `memory_dreaming_routes` when an administrator configures the route and re-authorize that principal before every model call. `configured_node` names the Node whose Agents and payer the administrator approved.
  - **Dedicated budget cap and watermarks**: reconciliation shares each scope's Dreaming route but is capped at 25% of `daily_calls` (minimum 1 when `daily_calls >= 1`) so it never starves Phase 1 extraction. Each call takes one unit from the route's own allowance and one from that share, so the share does not add to the daily limit. It tracks its own per-scope evaluation state separately from `metadata.processed` and distinguishes `Deferred` (route unavailable, budget cap, transient failure, or pending Stage 2 extraction) from `Unresolved` (insufficient evidence). Evaluation states reference both `Memory Episode` documents and disappear with them.
  - **Turns**: a route takes a turn at most every five minutes (`next_reconciliation`, claimed with `SKIP LOCKED`), and one sweep compares two scopes. A route that is unavailable or out of budget waits for its next turn. One turn reads a bounded set of episodes: the newest, some older ones chosen anew each time, and those on related topics.
  - **Shadow calibration mode**: `memory_dreaming_routes.reconciliation_mode` supports `shadow` (record verdicts and counter-evidence for auditing without changing any `Memory Topic`) and `enforce` (apply verified verdicts during synthesis). An enforced verdict on a pair replaces its shadow verdict.
- **Two-stage v1 verification** (within `Bounds` per job; zero calls when fewer than two eligible items exist):
  1. **Stage 1 (Episode text and metadata)**: compare candidate `Episode Fact` batches with `effective_at`, `occurred`, `source_kind`, `canonical_source_key`, and `origin_node`.
  2. **Stage 2 (Canonical source freshness guarantee)**: for every candidate whose `canonical_source_key` names a versioned source (a published Drive file), the host checks whether a newer readable revision exists that no `Memory Episode` usable in this scope covers. It checks **before** the paid call, so that no call is spent on replaced text, and **again after** it. A pair with such a source is `Deferred`, and its place goes to another pair. The host queues the Phase 1 extraction of the newer revision under the acting principal's own authority. If that principal cannot have it extracted, the pair stays `Deferred` all the same. Consequently, the winner of a `Fact Supersession` is **always** an admitted `Episode Fact`.
- **Stage 3 (`Closed` `Context Journal` expansion) is deferred out of v1**: expanding raw journals carries the widest privacy/leakage surface and depends on the Context Journal archive/erasure lifecycle worker. Stage 3 will be evaluated in a follow-up ADR only after measuring Stage 1–2 `Unresolved` rates in production.

### 4. Host validation gate, total ordering, and `Unresolved` caching

- **Strict total ordering eliminates cycles by construction**: `Supersede` requires `(winner.effective_at, winner.fact_id) > (loser.effective_at, loser.fact_id)`. Because `(effective_at, fact_id)` is a strict total order, concurrent workers cannot introduce supersession cycles (`A -> B` and `B -> A`).
- **Source authority hierarchy**: lower-authority automated facts (`run`, `external`) cannot automatically `Supersede` higher-authority human or published sources (`response`, `deliverable`, `message`, `drive`).
- **Condition and exception guard**:
  - The judge's strict JSON schema requires enumerating applicability/exception spans quoted from the older `Episode Fact` (`quoted_span`, `covered_or_overridden`). The host verifies every `quoted_span` is a real substring of the loser's text.
  - If the loser's text contains exception/qualifier markers (`except`, `unless`, `however`, `only when`, `only if`, `but `, `ただし`, `除く`, `例外`, `場合のみ`, `限り`) while `loser_conditions` is empty, or if any condition has `covered_or_overridden == false`, the host deterministically downgrades the verdict to `Unresolved`.
  - `Duplicate` additionally requires `mutually_equivalent == true` and compatible `occurred` ranges.
- **Fenced commit and `Unresolved` cache**: before committing, the host locks affected topic roots and verifies active `fences::admit`, canonical source freshness, Undo pins, and document revisions. `Unresolved` pairs are cached by `(pair_key, evaluated_fingerprint)` and re-evaluated only when either fact or its provenance changes. A pair that the judge does not mention counts as `Unresolved`, because every sweep would otherwise pay for it again.

### 5. Role-tagged provenance, dynamic validity, revocation resurrection, maturity, and cross-Node bounds

- Every `Fact Supersession` stores role-tagged provenance rows (`winner`, `loser`, `support`) in `memory_fact_supersession_sources`.
- **Dynamic validity via `admit`**: `phase2::gather` derives whether each enforced `Fact Supersession` is active by checking `fences::admit` on its `winner` and `support` provenance rows (honoring per-subject `AccessLoss` in `Personal` scopes and `tenant_shareable` when inheriting `Node` supersessions into `Tenant` scope) and excluding any fact with an active Undo pin. A pinned fact also stays when a verdict names one of its duplicates, and it keeps its own wording even while other verdicts still join it to a class of duplicates.
- **Cross-topic resurrection and `Erasure`**:
  - When `fences::withdraw` revokes a source referenced as `winner` or `support`, it clears `metadata.processed` on the loser's `Memory Episode` and marks the affected live topics for a rebuild. A verdict acts on whole classes of duplicates, so persisting, Undo, pin clearing and withdrawal also mark the episodes of every fact that verdicts join to it. This ensures that `dirty_query()` deterministically rebuilds each affected `Memory Topic`, even one that had become empty and was revoked.
  - On `Erasure` of any `winner`, `loser`, or `support` source, all matching `Fact Supersession`, `Unresolved` cache, Undo pin, and counter-evidence rows are purged in the same transaction so no erased reference survives.
- **Canonical ordering and `KnowledgeMaturity`**:
  - Deterministic synthesis joins facts with active `Duplicate` verdicts into equivalence classes first (deterministic canonical representative), whichever pairs were compared. An active `Supersede` verdict retires the whole class of its loser, because every member says the same thing. Between two members of one class it retires only the loser itself, and of two classes that retire each other the later winner prevails (without inventing transitive `A -> C` edges if an intermediate `B` is revoked; `A` and `C` remain eligible for fresh reconciliation).
  - `Duplicate` merges `origin_case_id` / `origin_run_id` lineage and flattened `ProvenanceRef` onto the canonical `Episode Fact` so paraphrased confirmations mature into `Pattern` (`Supported`) and `Convention`. To avoid over-drafting Registry definitions from LLM merges, v1 excludes LLM-merged `Duplicate` bonuses from automated `Skill` / `Playbook` `Candidate` drafting thresholds. `Supersede` never merges the loser's lineage into the winner.
  - `independent_evidence`, `contributing_nodes`, `procedure_like`, `multi_task_like`, and `contradiction` are computed over surviving canonical facts only so superseded losers never inflate maturity.
- **Cross-domain discovery and `Tenant` cross-Node guard**:
  - Routine reconciliation runs per `Memory Topic`; periodic cross-domain reconciliation uses PGroonga full-text candidate discovery within the same `Memory Scope`.
  - In `Tenant` scope, facts from different `origin_node`s never automatically `Supersede` each other unless they share the same `canonical_source_key` or the winner is a `Tenant`-published source; cross-Node differences stay `Unresolved` with Node attribution.

## Considered Options

- **Let Dreaming Phase 2 rewrite `Memory Topic` Markdown directly with an LLM.** Rejected: breaks deterministic rebuild on revocation and repeats LLM calls on every rebuild.
- **Run LLM reconciliation inside `phase2::sweep` / `sweep_tenant`.** Rejected: blocks synchronous Promotion/Unshare APIs on external LLM calls and risks duplicate billing across CAS retries.
- **Persist free-text rationale on `Fact Supersession`.** Rejected: expands Erasure redaction surface across winner, loser, and supporting sources; typed `ReasonCode` + fact references suffice for auditability.
- **Include Stage 3 (`Context Journal` expansion) in v1.** Rejected: carries the highest leakage surface and depends on the separate Context Journal archive/erasure worker; revisit after measuring Stage 1–2 `Unresolved` rates.
- **Allow newer `Node` facts to auto-supersede older facts from a different `Node` in `Tenant` scope.** Rejected: conflicting conventions across Nodes often reflect legitimate team boundaries rather than staleness.

## Consequences

- `Memory Topic` documents stay compact and up to date as facts evolve while keeping `Memory Episode` records immutable, reversible via fact-level Undo, and compatible with ADR 0242's instant three-way revocation and deterministic regeneration.
- Adds Tenant-owned RLS tables (`memory_fact_supersessions`, `memory_fact_supersession_sources`, `memory_fact_undo_pins`, `memory_reconciliation_states`, `memory_verified_counter_evidence`), plus `configured_by` / `configured_node` / `next_reconciliation` / `reconciliation_mode` on `memory_dreaming_routes` and `canonical_source_key` / `effective_at` on `memory_sources`.
- Audit, Undo, Undo-pin clearing, and `Verified` counter-evidence review are exposed as protected HTTP endpoints under `/api/memory/reconciliation/*`.
