---
status: deprecated
---

# Built-in Memory learns from versioned sources and shares facts within a Node

Built-in Memory currently learns principally from Context Journal ranges that a Run offloads. That couples learning to context pressure and leaves material such as a Drive publication without an originating Run uncovered. Extend [ADR 0126](../0126-every-agent-has-a-built-in-memory-on-its-own-model-admitted-without-a-person.md) with independent background extraction and consolidation. The Tenant stores facts in its existing Rust Hindsight engine, with a Node and source-specific access for each fact.

## Learning and billing

- Learn from Context Journals, human Thread messages, published Drive Versions and Deliverables, approvals, corrections, and feedback. Learn from external services within explicitly selected scopes. Each input must have a canonical identity, revision and verifiable authority.
- Background learning is opt-in. When a user tries to enable it, show the approvals, provider connections and spending settings still required. The system registers the Duty for that user. The user is its Requester under [ADR 0142](../0142-a-duty-acts-only-for-its-requester-and-an-event-is-input-never-a-requester.md). Register the Model and Agent versions through the Tenant Registry and use a [Catalog Approval Request](0096-a-catalog-approval-request-grants-its-requester-nothing.md) on the Duty's Node for the Agent and its dependencies.
- An eligible Duty uses its Requester's own ChatGPT Plan Connection. An OpenRouter-only user can use the Tenant's authorized OpenRouter Credential with explicit approval for background learning and a Duty Budget. Record the payer and provider route for each job. Consolidation across contributions uses the designated Duty Requester's allowance and only the inputs that Requester may access. A provider or payer change requires authorization for the new route.
- The OpenRouter candidates are GPT-6 Luna for extraction, GPT-6.1 Terra for consolidation and DeepSeek V4.1 Flash 1017 as an extraction alternative. An approved model still requires an eligible endpoint with structured output and the Tenant's Data Protection Level. An approved alternative may be selected under the configured model policy. An explicitly configured Plan Connection or Deployment-hosted model can serve a Duty when the policy permits it. With no eligible route or allowance, defer model work and show the reason on the Duty. Existing authorized memory remains readable.
- On source changes and Run closure, record eligible source revisions for the Duty to claim in bounded batches. Carry forward successful extraction coverage, including successful empty results. Retrying a failed or interrupted extraction uses the same source identity. Preserve offload-time learning for the active Run and share coverage with closing extraction under [#1205](https://github.com/kent8192/aidash/issues/1205).
- The Duty also discovers existing eligible sources that have no extraction coverage. Use the current readable Drive Versions by default. Earlier Drive Versions can be selected for historical learning. Include still-retained Thread messages and Context Journal ranges. Give corrections, approvals and explicit requests to remember priority over bulk publications and historical work.
- Extract source-supported facts first, then consolidate when admitted inputs change. Reuse the fact-level admission rules in [#1213](https://github.com/kent8192/aidash/pull/1213). The host attaches evidence and validates associations. A Run can complete even if its background learning job fails.

## Visibility and retrieval

- A fact from sources shared with a Node is available to users authorized to use that Node, including through a different Agent. A fact drawn from a restricted source inherits the source's reader boundary. An authorized person can publish material for the Node. Every evidence source contributing to a derived fact must permit its delivery.
- Store related users by role, including author, requester and reliably identified mentioned person. Store related Thread and Run identities when the records establish the relationship. A filter narrows existing access.
- Default retrieval to the current Node. Explicit REPL and Semantic Search queries can select another Node in the same Tenant when the caller is authorized to use it. Keep the tools separate and apply the same filters and access checks to both. Semantic Search requires an available authorized embedding route and index. Listing and keyword lookup remain available for stored facts.
- At Run start, supply a small relevant set and prioritize the current Thread. Apply an individual's preferences automatically only to work involving that individual. A published Node rule can apply to all of the Node's work. Recall reaches the model as data.
- Prefer an authorized correction during ordinary recall. Explicit source deletion or a loss of access suppresses affected facts and derived results. Independently supported facts can remain available. Ordinary expiry can leave a fact available while the originating authority remains verifiable. Mark the original as expired when returning the citation. Preserve Deletion Marks and active Run notices under ADR 0126. Ordinary replay cannot recreate a manually deleted Unit from the same source.

## Why this boundary

The old same-Agent scope limits reuse of knowledge from shared work. A single Tenant-wide audience would let a reader infer content from restricted sources. Tenant-wide storage with Node sharing and source-level restrictions makes public work reusable while retaining the access boundaries for private work. Assigning each Duty a Requester keeps model access and spending attributable when ingestion happens after a Run or without one.

## With the Topology's request-scoped recall

[ADR 0173](0173-a-thread-is-one-request-with-one-root-task-a-life-and-a-card.md)
recalls only facts whose source Thread the requester may read, shares them
across the Tenant for the same Agent and keeps a Duty's facts with that Duty.
Node sharing is a further audience beside those, not a replacement:

- A fact from a Thread source, such as a Context Journal range, a message,
  a Deliverable, a response, an external call or a Run, is recalled in
  another Thread only when the recalling Thread's requester may read the
  source Thread, as ADR 0173 requires, whatever the bank. The source Thread
  is the Thread whose bank holds the fact.
- A fact learned only from Drive files has no source Thread. The files' own
  access decides who may recall it, although the learning Duty stores the
  fact in its own Thread's bank.
- A fact in a Node's shared bank then reaches every Agent on that Node. A
  query that selects another Node reaches that Node's shared banks while the
  Run's identity may use the Node.
- A fact whose sources include a Run that worked for a Duty stays with that
  Duty, as ADR 0173 requires. This also applies in a Node's shared bank, for
  example to Closing Extraction of a Duty's Run.
- Otherwise the ADR 0173 audience decides: the same Agent while the Tenant
  shares memory per Agent, or the same Duty.

## Closing Extraction resolutions (#1205)

The four questions #1205 left open are settled here. The amendment to
[ADR 0126](../0126-every-agent-has-a-built-in-memory-on-its-own-model-admitted-without-a-person.md)
records the behaviour they describe.

- **Reasoning setting.** The extraction call uses the Duty model's configured
  reasoning setting, not the original Run's. A retained prefix is replayed only
  when its `reasoning` and `reasoning_effort` bytes equal the Duty request's;
  otherwise the Journal rebuild is sent. Reusing a Run's high reasoning would
  change the cost and the output format the extraction contract expects.
- **Offload-time replay.** Offload-time extraction does not replay anything. It
  keeps a fresh extraction request with the guidance context because it runs while
  the Run is still active and has no settled final request. Only Closing
  Extraction replays.
- **A `FAILED` Run's replay.** Closing Extraction replays the Run's last accepted
  inference request: the accepted attempt with the highest `first_seq`. A
  rejected, aborted or partially streamed attempt is never replayed, because its
  prefix was not accepted and its result is not in the Journal.
- **Truncated output.** A truncated extraction output is not retried with fewer
  facts. The only continuation is the `more` flag: the same prefix is replayed
  with the next call's guidance, up to four calls. This keeps the facts the model
  already returned and avoids a second, smaller attempt that could drop them.

## Acceptance

Show a deferred approval in the enable flow, prove it grants no execution and check authorization again after approval. Demonstrate a system-registered Duty learning from a Drive Version with no originating Run. Verify that user or provider revocation prevents subsequent calls and that a retry does not create a second charge. Cover a Node-shared source, a private source, an explicitly selected cross-Node lookup and a preference tied to a different user through both query tools.

Repeat the [#1205](https://github.com/kent8192/aidash/issues/1205) A1 scenarios against the current extraction contract, using its target of at least three of four target facts in the bank within ten minutes of the learn Run. Include a successful Run with no offload and a target available only in a Thread message or Drive Version. Record time to admission, actual downstream reads, answer accuracy and cost separately. Compare Luna and DeepSeek extraction with fixed consolidation, then compare Terra and Luna consolidation with fixed extracted inputs.
