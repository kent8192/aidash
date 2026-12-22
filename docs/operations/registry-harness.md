# Registry Harness operation

The Registry fixes the declarations and dependencies available to an Agent. Execution policy, current credentials and Catalog Approval determine whether a Run can use them. A Run keeps its admitted exact versions when newer versions are registered.

This completes the design recorded in [Registry Harness completion](../decisions/registry-harness-completion.md). The [capability glossary](registry-capability-glossary.md) describes provider origin; built-in capabilities also belong to the Registry. Related operations remain in [Registry capabilities](registry-capabilities.md).

## Context recovery

Context recovery does not require a compaction Decider or its Catalog Approval (ADR 0125). Approval and context-selection Deciders remain independent.

## Independent approval observation

The Tenant administrator can select an approved exact Shadow Decider with the `approval_observation` hook. This setting is independent of Auto Approval and initially disabled. Disabled observation makes no additional provider calls.

The dashboard exposes the setting and calibration report. The corresponding APIs are:

| Method    | Path                                                               | Visibility                                            |
| --------- | ------------------------------------------------------------------ | ----------------------------------------------------- |
| GET / PUT | `/api/tenants/{tenant}/approval-observer?node=…`                   | Tenant administration                                 |
| GET       | `/api/tenants/{tenant}/approval-observations/{kind}/{id}`          | Existing capability or Generation approval visibility |
| GET       | `/api/tenants/{tenant}/approval-observations/report?start=…&end=…` | Tenant administration                                 |

The per-approval path uses `kind=capability` or `kind=generation`. The observation itself distinguishes Tool call, Outbound, Web search, Page reading and Generation. Reports use a positive, end-exclusive range of at most 31 days; choose a shorter range if the 10,000-approval bound is exceeded.

Each approval freezes its observer version, configuration, original input cutoff and action references. Changing the setting affects future frames. A separate worker may finish after the person responds; it cannot settle, relabel or change the resumed action. Missing original state is reported as unavailable rather than replaced with newer input or retrospectively sent to a provider.

Observation attempts consume the selected observer version's call budget per originating Run, or per Generation request when there is no Run. A lost worker's uncertain paid attempt remains charged; recovery does not repeat the call. Provider-reported cost is retained in Decision Evidence, with unknown values distinct from an explicit zero. These attempts create no Usage Record.

Only an enabled User's explicit allow or deny is a calibration label. Rule, Auto, Bypass, expiry, cancellation, revocation, pending and unavailable outcomes have separate counters, including missing observations for each approval kind. The report shows the 2-by-2 table, denominators, coverage and independent category-risk bands. The maximum category probability is a risk score; neither it nor its complement estimates the person's approval probability. Fixture agreement does not establish human calibration. Reports never change thresholds or enable automation.

## Context sources

Source declarations pin their provider operation and exact read, write, detail and selection dependencies. Private content remains in its owning authorized store. Sources support bounded Always contributions, OnDemand access through declared tools, and explicit Scored Shadow or Enforce selection. Shadow preserves the original request when classification is unavailable. Enforce pauses with a typed reason instead of including unscored content.

The native resolver compiles only admitted automatic declarations into an ordered lifecycle plan. Handles bind to the Run and its immutable snapshot and are checked again before collection. The Harness iterates instruction, fixed-data, bounded-snapshot and budgeted-data phases; native provider dispatch and output targets stay in the server adapter. Additional native providers can join an existing phase without a Harness branch. Implicit sources retain their established prompt bytes, ordering and revision/retrieval caches. OnDemand sources remain discoverable through their declared tools and are excluded before automatic content reads.

For an OnDemand Skill source, load the capability before reading its `SKILL.md` through the declared asset reader. The read requires the loaded Skill's exact identity and digest, the source's pinned reader and current read authority. Loading alone does not inject the body into the model request.

`context_source` is optional on native source and memory declarations. Leaving it absent preserves the default rendering, and the adapter then uses the query order of the running release. `accepted-inputs-first@1` is the only Query Policy: it places authorized accepted inputs newest first, followed by the Task seed, within a UTF-8 byte bound. Long recent inputs can therefore cut off the Task seed. Registration writes the policy into a new source or memory declaration that omits it. The earlier `task-inputs@1` policy is retired: registration refuses it, and `registry/0132_accepted_inputs_query_policy` refuses to apply while a stored declaration still uses it. A stored declaration that omits `query` counts, because that omission meant `task-inputs@1`. A Run refuses such a declaration too, so an old definition never silently gets the new order ([ADR 0249](../adr/0249-enforce-latest-registration-defaults-and-unify-query-policy.md)).

The order trades the Task for recent corrections. A Domain test ranks the same four documents by word overlap for both orders, under the same byte bound:

| Wanted document                                      | Bound | Rank, `accepted-inputs-first@1` | Rank, retired `task-inputs@1` |
| ---------------------------------------------------- | ----: | ------------------------------: | ----------------------------: |
| The newest correction, after an older instruction    |    64 |                               1 |                             3 |
| The newest correction, when every text fits          |  4096 |                               2 |                             2 |
| The Task, beside a short correction                  |   128 |                               1 |                             1 |
| The Task, when one long recent input fills the bound |   128 |                               4 |                             1 |

The last row is the cost of the new order: a recent input that fills the bound removes the Task from the query. Word overlap stands in for the embedding index, so these ranks compare what survives the bound, not an embedding model. No comparison with a live embedding provider has been run.

For a Run on another Node, the Receiver and the Home build the query with the same Domain function from the texts each is authorized to read. The Home compares the Receiver's query with its own and refuses a difference.

`Run` volatility places attributed data in the stable source prefix; `Step` is the conservative default. Scored selection requires both declared preview/query disclosure and current disclosure authority to the exact selector routes. A declaration alone cannot permit disclosure.

Required-Home retrieval and its receipts remain mandatory. Those contributions allow Always or Scored Shadow; OnDemand and Scored Enforce are rejected even when a declaration claims `required_home: false`. A source selection never adds a second memory writer or widens remote write authority.

Fetched candidates, selection proposals, final fitting and accepted inference delivery are separate stages. Dropped content earns no delivery receipt. Candidate completeness describes that exact revision/range, not permission to replace an underlying memory record. Omitted detail uses its exact declared operation and rechecks the current revision and authority.

## Undeployed schema cutover

Aidash is undeployed. Recreate development data that contains the previous normalized Agent graph, incompatible Run snapshots or legacy inline research journals. Do not rewrite immutable versions or replay them through a compatibility bridge. Follow [ADR 0125](../adr/0125-compaction-offloads-to-the-context-journal-and-no-model-decides-what-is-kept.md) and the existing development setup for the current schema.

Research journals and their retention were removed with the Research category (ADR 0138, #987).
