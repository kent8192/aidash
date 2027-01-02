---
status: accepted
---

# Every agent has a Built-in Memory on its own model, admitted without a person

Decided on 2026-11-10 for #852. Native memory needed an explicit Binding, several role definitions each with a Catalog Approval, a Workspace semantic index and a recovery ledger. Its failure paused the Run (ADR 0059). In practice no agent had memory, and Run-learned facts waited in a review inbox that unattended Runs never empty (#141).

Every agent now has Built-in Memory as tools to retain, recall and reflect. Extraction and reflection use the agent's own model and Provider Credential. Search is local, by keyword, time and links, so content goes nowhere new and no approval is needed. Semantic search joins only when the Tenant approves an embedding.

Recall enters the context once, at Run start, from the Task text. When compaction offloads results, facts are extracted from them in the background into a Run-scoped memory, which moves to the cross-Run memory when the Run ends. Admission is automatic, with no review and no unreviewed marker. Contradictions are reconciled into observations, as upstream Hindsight does.

Each fact names its Run and Context Journal range. A later Run reads details back from that range under its own authority. What memory recalls reaches the model as data. Memory is shared within a Workspace by default, and a Tenant setting widens it to the agent across the Tenant.

## Considered Options

- **Keep human review of Run-learned facts (the port's deviation from upstream).** Unattended Runs leave candidates to expire, so nothing is learned. Rejected. Injected text is contained instead by provenance and by returning recall as data.
- **Inject recall into every inference.** Hindsight's own sde-bench found per-prompt recall worse than no memory, and it costs a lookup per step. Rejected in favour of once at Run start.
- **Register each completed Run's history as an Artifact.** Too heavy for every Run. The Context Journal already lives as long as its Run, so facts point into it instead.
- **Use extraction as compaction's store for reading back within a Run.** Rejected; see ADR 0125.

## Consequences

- A Built-in Memory failure is a tool error returned to the model. ADR 0059's pause remains for memory a Tenant binds explicitly.
- Built-in Memory must work without a Workspace semantic index and without a recovery ledger, or #852's PR names where it does not. Automatic admission needs a default cap and eviction, because recall loads the whole bank.
- After a Run's Context Journal expires, only its extracted facts remain.

## Amendment (2026-11-17)

A Run that a Remote Grant started recalls and writes memory through its Home (ADR 0139). Recall reads the Home Workspace's published bank and the Agent's participant bank there, as the Run's starting context already did, and writes go only to the participant bank, so nothing the Run learns stays on the receiving Node and it never writes the Home's shared memory directly.

## Amendment (2026-11-23)

Task-start recall ranks facts that match any literal keyword from the Task title and description.
Unicode word segmentation also supplies keywords for prose without spaces, such as Japanese.
The Thread owns the bank by default under ADR 0140. Tenant-wide sharing also considers the
same Agent's facts in other authorized Threads. The number of distinct matching words determines
priority across eligible banks. Recall looks past oversized facts to fit up to eight facts
in 1024 UTF-8 bytes of JSON, including their Unit IDs, revisions and provenance. Each inference
reloads the selected revisions under current authority.

## Amendment (2026-11-24)

"Semantic search joins only when the Tenant approves an embedding" was never built: the built-in policy fixed `embedding: None`. A separate memory approval would also repeat the compaction Decider problem (#540), where an approval nobody gives means the feature never runs. #1123 settles it without one:

- Built-in Memory searches by meaning only when its bank's Thread has an enabled semantic index, and it uses that index's embedding (`thread_index_embedding` in the built-in policy). Setting up the Thread index is the opt-in; memory adds no approval of its own, because its facts go to the same embedding the Thread's sources already use.
- Without an enabled index, recall stays keyword, time and link search, exactly as before.
- Facts are embedded like the Thread's other sources and on the same ledger. Facts admitted before the index was enabled are embedded when it is. A fact the index cannot take (source limit, text size) stays keyword-only instead of failing the memory write.
- Disabling the index or changing its embedding is refused until the request confirms that it deletes or recomputes the embeddings of the Thread's memory facts (`acknowledge_memory_embeddings`). After disabling, search by meaning is off and the facts stay.
- An embedding failure during recall (outage, exhausted balance or Budget, a fact not yet embedded) leaves keyword, time and link search and is logged; it is not a tool error.
- Consolidation still compares facts by keyword. Memory work whose model calls go through a remote origin stays keyword-only, because the remote reservation names a Registry role and the Thread index embedding has none.

## Amendment (2026-11-25): a person's deletion marks what was learned from it (#928)

When a person deletes a fact, the facts learned from Task executions that recalled it are marked, not withdrawn. The mark spreads to facts learned from Task executions that recalled a marked fact. Recall returns a marked fact with the deleted fact's text and asks the model to rely on it only if it does not depend on that fact. Marked facts rank below unmarked ones. A new revision with new evidence clears the mark. Running Task executions that read the deleted or a newly marked fact are not stopped: they receive a platform notice before their next inference. The memory's own evictions, corrections and reconciliations cause no Deletion Mark.

The person's deletion and the bounded walk commit together. The walk includes every Journal range of a Task execution that read the deleted fact and observations reconciled from marked facts. Run read records keep the source references of the revision delivered. The impact preview reports counts without quoting facts. Waiting Task executions receive their notice on resume, and Remote Grant executions receive it from Home. The Context Journal records the notice as platform data, and Run events record its arrival.

A live comparison chose this over withdrawing the facts. DeepSeek V4.1 Flash, with the learned facts recorded by hand and the Agent told to consult memory, gave these results:

- **Nothing re-checkable.** Withdrawing every affected fact removed every poisoned answer (8 of 10 to 0) but also every true fact the same Task executions had learned (9 of 10 to 0). A mark without the deleted text did no better: the model distrusted all marked facts (0 of 8 kept). A mark quoting the deleted fact removed the poisoned answers (11 of 12 to 0) and kept the unrelated facts (11 of 12 kept, against 11 of 12 with no cascade).
- **Source re-checkable.** Poisoned answers were rare in every arm (at most 1 of 32, in the one-hop arm).

### Considered Options

- **No cascade.** Poisoned facts keep answering when nothing can be re-checked.
- **Withdraw facts one hop away.** Poisoned facts two hops away survived (4 of 5 invoice answers poisoned), and the true facts of the first hop were lost.
- **Withdraw transitively.** Removes the poison, but also every unrelated fact the same Task executions learned.
- **Stop Task executions that read the deleted fact.** Built-in Memory failures are tool errors, not stops (above). A notice lets the execution re-check its own work.

## Amendment (2026-12-06): Closing Extraction learns from the Journal at Run end (#1205)

"Facts are extracted from them [offloaded results]" no longer bounds what Built-in
Memory learns. Whether a Run learned a fact depended on context pressure: a large
window, or a Run that finished in a few steps, learned little or nothing
([#1205](https://github.com/kent8192/aidash/issues/1205)). Offload-time extraction
stays, because a running Run can recall its own facts (`units.rs`), but it is no
longer the only source.

- When a Run reaches `COMPLETED` or `FAILED`, Closing Extraction extracts the part
  of the Context Journal that offload-time extraction has not covered. A person's
  `CANCELLED` Run is not a source. The job is enqueued at the terminal transition;
  the durable discovery sweep is only a fallback.
- It replays the Run's last accepted inference request byte for byte and appends
  one user message asking for facts. The replayed prefix is the system prompt with
  its salt, every tool definition, the messages, `session_id` and the cache
  markers, so the prefix holds exactly the part not yet extracted and the request
  hits the provider prompt cache. An offloaded result appears there only as a
  marker. When the retained request is gone, the equivalent request is rebuilt
  from the Journal and sent without a cache hit.
- The final Model Turn is a source; the Task title and description guide what
  matters but are never evidence alone. Error results, `memory_*` and `journal_*`
  results, and results of external MCP invocations are excluded. The replayed
  prefix is not edited: the appended instruction says to skip those results, and
  validation drops any fact whose cited revision points at one. A final Model
  Turn that cites none of them is still learned.
- Each call returns at most 16 facts and says whether more remain; a continuation
  replays the same prefix, at most four calls. Each fact cites the Journal
  revision of the result it came from, or the range of the final answer, and
  validation accepts a cited range contained in the supplied ranges.
- This does not change what offload-time extraction sends: it never replays a
  request, and a `FAILED` Run's Closing Extraction replays the last accepted
  attempt only.

[ADR 0196](deprecated/0196-built-in-memory-learns-from-versioned-sources-and-shares-facts-within-a-node.md)
extends this with learning from versioned sources and Node sharing.

[ADR 0189](0189-check-conducted-read-dependencies-before-handoff.md) defines how a reader of a Run’s output checks the sources of the facts it recalled.
