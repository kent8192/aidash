# Native preserves the Stable Prefix without directing Agent behavior

Decided on 2026-12-15 for [#1757](https://github.com/kent8192/aidash/issues/1757).

The Harness owns prompt cache optimization for all Native Agents. It must append new context by default and identify each exception with a machine-readable reason. This preserves Agent autonomy over task decomposition, Subnodes, tools and Skills while making unexpected changes to earlier context detectable.

## Scope

The Harness and provider adapters must preserve authorization, Tenant isolation and task quality. An Agent needs no caching instructions. External Agent Plugins control their own prompt construction and require separate evaluation.

Preserve ADRs 0016, 0018, 0115 and 0188. Apply ADR 0202 with the image amendment below. In particular, a route must pass its live probe before a Run can append exposure changes in history.

## Evaluation

Use OCR as the first benchmark. Evaluate the whole benchmark and each model separately. In both cases, target a Prompt Cache Hit Rate of at least 95% and a Prefix Reuse Rate of at least 99%. Require 100% Prefix Preservation Rate from the Harness on every Native route, including routes without provider caching. These are independent targets. A request can reuse every eligible token and still contain substantial new input.

Pool Main, Summary and Auxiliary input, including first requests. Divide total cache reads by total input tokens for the Prompt Cache Hit Rate. Report each purpose separately and show distributions by Agent and Run. Report missing usage separately and withhold a verdict when the evidence is insufficient.

Also target **99.99% previous-input reuse** for the supported mix and each
supported model. This operational comparison with Codex uses a proxy.
For each subsequent dispatch, take the smaller of current cache reads and
the preceding input token count. Divide the sum by all preceding input
tokens in those pairs. Cap each pair before pooling. Include displaced
input, even after compaction, and exclude preceding output. Apply the
threshold to unrounded counts. This statistic cannot establish which tokens
the provider reused. Keep the eligible-prefix and preservation tests independent.

Preserve task quality first and prefer lower total task cost when the goals conflict. A cheaper result below target still misses that target. Padding, retaining unnecessary history or making extra calls to inflate any rate invalidates the comparison.

## What must remain stable

Compare model-visible input after the provider adapter has applied its transformations. A journal can grow by appending entries while the adapter changes earlier input. Only the provider can observe its internal token sequence.

Keep the full Request Head and stable initial context fixed within a Run. Extend ADR 0188 to every route that passes live checks for tool correctness and cache reuse. On those routes, ordinary Loads and Unloads append Exposure Entries. Preserve head rebuild on unsupported routes. Time, progress and remaining budgets must never change the head.

Permit a rewrite for context limits requiring compaction, exposure budgets requiring a Head Rebase, authorization revocation or confidential data removal, provider compatibility fallback, or an explicit model or route change. Record a typed reason. Reordering history for convenience is a violation. Development and tests fail on violations. Production records a diagnostic and continues for a cache-only violation. Stop before dispatch if authorization or confidentiality is at risk.

## Evidence and acceptance

Count the prior tokens that should have remained reusable, even when an unintended rewrite loses them. For example, reading 6,000 of 20,000 eligible tokens yields 30% reuse even if only 6,000 still match. Only the portion made ineligible by a justified rewrite leaves the reuse denominator. Keep the unaffected portion eligible and all resulting input in the hit denominator. Report compaction and Head Rebase counts and the lost tokens for each. Never exclude an entire attempt merely because it followed compaction.

Assess preservation against the required prefix established before comparing the new input. Compare the exact model-visible bytes up to the first difference. An unexpected difference fails preservation even if a provider serves the changed input from a different cache entry. Conversely, an intact prefix with zero provider reads passes preservation and misses reuse on eligible input. Count only reads attributable to eligible prior tokens for reuse. When attribution is unknown, do not substitute total reads or infer provider tokens from byte counts. Include previous output only to the extent it is actually resubmitted and demonstrably reusable on the route. Report uncertain output separately. Keep estimates separate from measurements. Estimates cannot certify the 99% target.

Exclude proven pre-dispatch rejections from provider usage and report them separately. Preserve unknown values under ADR 0018. For each provider rate, require the conservative lower bound to reach the threshold, allowing no hits on missing usage and using proven upper bounds on its denominator. When the bound cannot be established, withhold certification. For example, 95,000 known reads over 100,000 known input tokens and up to 1,000 unknown input tokens guarantee only 95,000 / 101,000.

Record Tenant-protected digests for instructions, tool definitions, capability index, Skill bodies, history prefix and routing identity. Link the previous request and record the first divergence, rewrite reason and provider usage when observable. Keep prompt content out of diagnostics. A changed digest alone cannot establish the cause of a provider miss.

Apply structural checks to every Native model in ordinary CI. Evaluate the two provider rates on representative live benchmarks for cache-capable models. Publish unsupported usage and the effective all-model hit rate separately, preserving uncertainty. A live benchmark miss does not automatically block every release.

## Context over a Run

Keep the stable initial context and Request Head across compaction wherever ADR 0188 permits. Measure the prefix lost on each compaction. Within the existing window and Reply Room constraints, tune when to compact using measured cache read and write costs, inference costs and task quality. This decision adds no model call. Keep ADR 0125's staged recovery.

Choose a tool result's representation on arrival according to size. Each tool supplies a deterministic compact view that keeps evidence, errors, identifiers and values needed for subsequent actions. Preserve access to the original through authorized Journal Query. Repeat reads still execute and recheck authorization. Replace a repeated result with a reference only when its version and content match and the full result remains visible. Restore the necessary content after compaction.

Append durable state changes as deltas. Replace volatile state only in the trailing portion. Keep one current Run Message Summary after history under ADR 0202 and measure the cost of refreshing it.

## Routing and shared input

Within a Tenant, arrange common Harness instructions, Agent instructions and fixed tool and Skill definitions before Run-specific data and goals, subject to instruction precedence and provider layout. Follow those with history, then the current summary and volatile inputs. Preserve the Tenant Cache Salt and per-Run Sticky-routing id. Identical authorized input can benefit other Runs and Agents in the same Tenant. Never transfer history or permissions to create a match.

Honor provider pins, authorization, retention, residency and availability requirements. Among permitted choices, compare effective cost including cache effects and latency. Count only observed cross-Run hits. Do not issue dedicated warm-up requests.

Replace a Model Call with code only when its result is fully deterministic and requires no semantic judgment. Verify each change against its existing decision contract. Keep semantic evaluation and independent quality judgments with the model.

## Recent images

Build on ADR 0208, which already supersedes ADR 0053’s single-use images. The current Native V5 candidate uses ordinary replay under ADR 0208’s route and request limits. A separate retained-history budget remains available for explicit comparisons and previously pinned Runs. A note alone cannot support a direct visual comparison with the previous page. Keep recent selected images in their original history positions within budget, preserving image identity and version. At compaction, replace older images with references and available notes. An Agent may retrieve the same version again while it remains available and authorized.

Selection, retention, Media Route approval and revocation still govern every use. Keeping an image in context grants no right to extend its lifetime or send it after revocation. Measure OCR quality, total cost and cache reads on each route. Replaying an image consumes context even on a cache hit.

## Context for Model Calls

Choose context by purpose. A Summary Stage may reuse the Main Stable Prefix as far as its instructions and permissions allow. A Goal judge keeps independent instructions and the evidence needed for judgment. Preserve common input across repeated judgments of the same Run without allowing the working Agent's instructions to direct the judge. Memory roles and other independent evaluations use their own stable instructions.

A helper that genuinely continues the main work may branch from the same authorized context when the instruction semantics match. Copying unrelated Main history into a Model Call merely to obtain a cache hit would increase cost and could bias an independent evaluation. Track reuse by purpose and keep Summary and Auxiliary usage distinct.

## Compatibility and recovery

Pin the new rendering only for newly admitted Runs. Resume existing Runs with their original rendering, even across compaction. Reconstruct input deterministically from the Context Journal and pinned settings and verify it against persisted digests. Do not store a second copy of the prompt. If reconstruction differs, try the compatible renderer first. If only cache continuity is lost, record the reason and rebuild safely. Stop if meaning, authority or evidence cannot be preserved.

Keep the Tenant and Run routing identity across Worker, Pod and lease changes. Resume after a wait without keep-alive calls or forced compaction. Record elapsed time and observed reuse. A gap alone cannot prove eviction.

An unchanged retry preserves the input and routing key. Give each retry its own Inference Attempt under the same Stint or Model Call. Account for each attempt's usage and cost, preserve unknowns and apply an accepted response to history only once.

## Cache Diagnostics

The executing Node stores a separate Cache Diagnostic by Inference Attempt ID. A diagnostic write failure alone permits inference to continue. Expose the gap in measurement coverage and account for it in certification. Preserve the existing authorization, accounting and Usage Record guarantees.

Distinguish initial requests, new input, Head Rebases, compaction, authorization changes, route changes, compatibility fallbacks, unexpected changes to the head or history, provider misses and unknown causes. Attribute different token ranges separately when evidence permits, without counting a miss twice. A provider miss requires evidence that the relevant input was preserved. Do not infer eviction or load balancing from a miss.

Protect diagnostic digests with a versioned, purpose-separated HMAC-SHA-256 key per Tenant. Distinguish key rotation from input changes. Exclude prompt text, images and credentials. Retain detail for 30 days and daily aggregates for 180 days by default, subject to shorter Tenant retention and deletion rules.

Limit access to existing authorized diagnostic readers within the Tenant. Keep diagnostics out of ordinary Agent context and do not automatically federate details. Provide the same rates, token counts, measurement coverage, rewrite and miss breakdowns through the CLI, API and Dashboard, filterable by model, Agent, Run, purpose and period. Identify unavailable measurements explicitly.

Reuse serialized input and verify additions incrementally. An ordinary append must require neither a full history scan solely for diagnostics nor an extra model call. Measure the overhead in the benchmark.

## Release evidence

Use deterministic structural checks in ordinary CI. Test the numerical targets through the normal Native entry point on a predeclared mix of real and synthetic tasks. Publish the aggregate and each model's result alongside every workload's result, feasible range and causes of loss. Never change the denominator, drop failures or select workloads after seeing scores.

Compare fixed revisions with the same inputs, Agent definitions, tools, Skills, model versions, routes, budgets, concurrency and environment. Historical rig observations motivate the work but cannot establish a causal improvement. Quality must meet predeclared noninferiority criteria. Unauthorized access, data loss, missing required pages or false completion disqualify the candidate. Require total inference cost per verified completion at or below baseline and aim for a 30% reduction. When actual charges cannot be measured, leave the actual-cost verdict open. Evaluate cache rates, token efficiency and reference-price estimates independently. An estimate cannot establish actual savings.

A safe, economical improvement can ship below a cache target. Keep the shortfall open and preserve its measured causes. Roll out by route and capability for new Runs only, with independent rollback controls. See the [implementation and evaluation plan](../evaluation/2026-12-15-native-prompt-cache.md) for the comparison and rollout sequence.

## Implementation note, 2026-12-17

New Native V5 Runs pin the Task assignment in the initial message. Step state carries the Task ID, revision, Goal, status and outcome fields together. Accepting a Goal appends the new state to history. Runs saved before this change retain their original rendering on resume.

On routes without in-history delivery, a successful Skill load can change an instruction block. Record the compatibility rebuild when the mounted Skill revision advances with changed content or the matching Registry release receipt is followed by changed content for that same release. A repeated load with unchanged content does not justify a rebuild. Unexpected changes remain visible in diagnostics. A strict development check rejects the attempt before dispatch and preserves its diagnostic without terminating the worker.
