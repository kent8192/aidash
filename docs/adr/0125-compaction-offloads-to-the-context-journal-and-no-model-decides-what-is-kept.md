---
status: accepted
---

# Compaction offloads to the Context Journal, and no model decides what is kept

Amended by ADR 0221 (2026-12-15, #1733): a summary is the Run's own output; its provenance is the Run Inputs of the sources it shows, and no source outside them is rechecked.

Decided on 2026-11-10 for #850. A live comparison of 340 Runs on 2026-11-07 found that a compaction Decider did not raise task completion. Jev with `compaction.keep/1`, the built-in configuration, passed 29 % of four recovery tasks. Recency with `compaction.fit/1` passed 69 %, Jev with `fit/1` 63 %, Clef with `fit/1` 61 % and a fixed rule 54 %. The same window on the `calibrated` estimator passed 11 of 12 Runs without compacting at all, because `bytes` counted about 4.6 times the provider-reported tokens. No surveyed harness defaults to an external pruning judge, and summaries alone lose recall that a retrievable original keeps (MemGPT, Hermes, LongMemEval).

We removed compaction from the decision layer and rebuilt it in four layers. Nothing leaves the Context Journal:

1. On arrival, a tool result too large for its share of the window becomes an Offloaded Result.
2. When a request does not fit, the oldest tool results become Offloaded Results in one batch, down to about 70 % of the window. The protected recent tail is bounded by size as well as count, and the newest Model Turn is always kept.
3. If that is not enough, the Summary Stage folds older events into the Execution Summary with the Agent's own model.
4. The Agent reads any offloaded content back with Journal Query, read-only code it writes against its own Run's Context Journal.

Each marker names the Context Journal range of its original. The Run pauses only when nothing makes the request fit. New model definitions default to the `calibrated` estimator, which keeps the byte bound until it has enough samples.

## Considered Options

- **Keep a compaction Decider, with `fit/1` as the built-in rule.** On `fit/1` it matched recency and did not beat it, and it costs a Catalog Approval, an OpenRouter binding and a disclosure for every Tenant. Rejected.
- **Summary as the main layer, as Claude Code and Codex do.** Summaries lose details that a later step needs, and the strict validation of ADR 0010 paused 19 of 35 summary-only Runs. Rejected as the main layer; kept as the third layer.
- **Hindsight-style fact extraction as the store compaction reads back from.** Extraction drops the mid-page sentence and the identifier that recovery tasks need, and its measurements cover conversational QA only. Rejected for reading back within a Run; Built-in Memory (ADR 0126) keeps cross-Run facts.
- **Let a model call itself from inside Journal Query, as RLM does.** Deferred until a measurement shows the need. A Subnode Task may instead carry a Journal range for members to search.

## Consequences

- Superseded: the compaction parts of ADR 0042 (built-in compaction Decider), 0056 (`staged` outcome), 0066 (Routes for compaction), 0102 (start check), 0105 (`fit/1`) and 0107 (compaction builder). The approval Decider, the Auto judge (ADR 0077), Decider Routes and Decision Evidence for them are unchanged.
- ADR 0010 changes in three places. The Summary Stage uses the Agent's own model instead of a separately approved summarizer, because the Context Journal stays readable and the content goes nowhere new. Goal, people's words and tool outcomes are copied from the Context Journal rather than written by the model. An unsupported item is dropped instead of rejecting the summary, although dropping an item of the previous summary still rejects it.
- Journal Query runs on runner/1 without network, writes or tool calls, in a kernel apart from `code_interpreter` and keyed to the Run. It needs no Catalog Approval because it reads only the Run's own Context Journal, with revoked content replaced (ADR 0046). Its output reaches the model as data. Without a Runner, a code-free fallback offers search and range reads. Reading the same range back repeatedly sends it to the Summary Stage instead of starting a loop.
- The summary prompt and marker wording are optimized offline with DSPy/GEPA on a panel of model families. Each candidate is scored on the worst family with probes generated from the Context Journal. Aidash runs on any OpenRouter model, so it cannot optimize per model.
- Aidash is undeployed: compaction Decider records and approvals are removed, not migrated.

## Amendment (2026-11-13, #942)

On the Native Projection Version the Summary Stage continues the main request instead of sending a separate one. It sends the main request's instructions, tools, attachments and history through the last entry it folds, then one message: the call IDs to fold and the previous item IDs as data, and the summary instruction from Aidash. The provider therefore reads that input from its prompt cache. Before this, a summary read none of it. The summarizer is still the Agent's own model, so nothing reaches a new recipient. It now also sees the history around the folded turns, which the main request already sends to that model. The output schema, validation and adoption are unchanged.

The continued request keeps the Agent's reasoning settings, and its output limit adds the main request's output limit to the summary's, so reasoning cannot use up the summary. Legacy and Ordered Runs still send only the task, the previous summary and the folded events, without reasoning. So does a Native merge in three cases: its continued request does not fit the window, its main request offers provider tools, or it shows a source a summary cannot recheck. Provider tools could run during a summary with no audited call, and dropping them would change the prefix. The sources a summary cannot recheck are an observation page, a workspace record other than a message, workspace entries other than messages, recalled memory and a declared Run source.

The summarizer sees everything the continued request shows, so its prose can carry content outside the turns it folds. The summary therefore depends on every source that request shows: each tool call through the last folded entry, each message read there, the Run messages in history, the messages the run-message summary and media observations came from, and the messages listed in workspace evidence. These are rechecked like the folded ones, so withdrawing any of them discards the summary (ADR 0046). Research revoked or expired since the step began is applied first and the step starts again from the redacted projection, as before a main request. A summary response that calls a tool or carries provider activity is never adopted, in either form.

Native step states and evidence lie outside Model Turns, so the Summary Stage never folds them. Offloading replaces older evidence item by item and keeps each item's identity, so an offloaded item is never appended again. The latest step state is never offloaded.

## Amendment (2026-12-04, #1318)

Models with a context window of at least 400,000 tokens use a Compaction Threshold of 400,000 for ordinary Run inference. The Request Estimate includes reserved output and media. Required request content can raise the threshold within the provider window, and a provider overflow can lower the available window.

The arrival allowance for tool results still derives from the provider window. This lets the model see a newly fetched result in full when it fits after older material is offloaded. If the request remains oversized after that pass, the harness can offload results from the newest Model Turn, largest first, until the request fits. Its calls and the references to their results stay in the projection.

## Amendment (2026-12-13, #1634)

A long Run exhausted its eight attempts after six adopted summaries, one failure before dispatch and one failure after dispatch. A lifetime ceiling stopped the Run even though ordinary inference kept advancing. The default Summary Allowance guards against repeated calls while trying to reach the next ordinary inference (ADRs 0143 and 0146). Money Budgets still apply to every call.

The Run starts with eight calls and gets a fresh eight only when it records an Accepted Response for an ordinary Run step. Adopting a summary, resuming the Run or replacing a worker leaves the count unchanged. Multiple summaries needed to fit the same request share that allowance.

Reserve a place before dispatch so concurrent retries cannot spend it twice. Each durable provider dispatch consumes one place, including a failed call or a retry. Count historical attempts whose dispatch status is unknown. Release a reservation only once the attempt has closed with proof that it never reached dispatch. Keep every attempt and Usage Record. A released reservation grants no authority to retry a denied read.

An explicit `summary.call_budget` keeps its original meaning. Every attempt, including a failure before dispatch, counts against a single limit for the Run's lifetime. Apply the renewable rule only when the pinned policy establishes that the default was used. Treat ambiguous stored policies as explicit, even when the value is eight.

Apply the same accounting to existing Runs with a confirmed default. Reconstruct consumption since the last accepted ordinary inference from durable records, including all attempts since admission if none has been accepted. Preserve the original journal, provider accounting, model binding, approvals and source checks.

An upgrade leaves paused Runs paused. If recalculation restores an allowance, show that Resume is available and wait for the person to act. A previous `summary_unavailable` pause can also reflect missing approval or provider failure. Recheck the cause and current authority on Resume.

When a required summary would exceed the allowance, pause with `summary_allowance_exhausted`. Report the scope, usage and limit, how much the last summary saved, and how much more space the request needs. Distinguish this pause from a missing approval, a denied source or a provider failure.

After default exhaustion, only the person authorized to resume the individual Run can request Manual Recompaction. Apply the same checks for local and remote Runs as for their respective Resume actions. Audit the action and bind it to that Run and pause so concurrent clicks and retransmissions authorize at most one dispatch. Agents, bulk actions and ordinary or automatic Resume grant no extra calls. An explicit lifetime limit cannot be extended.

One authorization covers one provider dispatch, even if the output is truncated. On truncation, pause again and use a smaller range of whole Model Turns for the next separately authorized attempt when possible. Every call remains subject to authority, disclosure and spending checks. Continue the same Run if the request fits, and renew the default allowance only after ordinary inference succeeds.

## Amendment (2026-12-13, #1661)

A Run with one Model Turn after its Execution Summary had no older turn left to summarize. Later, even replacing its latest tool result could not make the request fit. The previews for prior states and evidence had accumulated outside the turns that summaries absorb.

Historical step states and evidence outside the protected tail become eligible for grouping once they have reached an accepted ordinary inference. No Execution Summary is required. Its coverage describes Model Turns and cannot establish delivery of the state or evidence between them.

Bound the space that those entries occupy in the Context Projection, including the references themselves. Keep the usual previews of up to 300 characters until compaction is necessary. Use the existing `offload_target`, by default 70% of the fitting window, as the target for the complete request. Shorten or omit the oldest previews first, then group references into Context Journal ranges if individual markers still take too much space. Keep the originals discoverable through Journal Query. Grouping affects only the model's view and never expands the scope of Built-in Memory extraction.

Preserve the latest state, inputs awaiting their first inference and protected read-backs. Keep each evidence identity, delivery status and read dependency independently of what the model sees. A range in the projection grants no read access and establishes no evidence of delivery.

If reducing older material still leaves the request too large, offload eligible results from the latest Model Turn, largest first, only until the request fits. This applies even when the result intake and fitting windows are equal. Keep the turn, its calls and their matching result references. The grouped intake rule remains unchanged. Preserve Journal originals and Reply Room, and pause with `context_unreducible` if mandatory content still cannot fit after all eligible reductions.

### Model registration

For a ChatGPT Plan Connection, offer the provider's default context window (initial selection), its reported maximum and a custom token count. Reject a window above a known provider maximum. When the provider omits the maximum, show that it is unknown, omit the maximum preset and keep manual entry available. The provider must still report its maximum output tokens for registration (ADR 0169).

ChatGPT, OpenRouter and Keyless model registration all offer the same independent choice of Compaction Threshold for ordinary inference. Pin the choice to the model version. Existing Runs keep their window and compaction settings.

| Setting             | Compaction Threshold                                                     |
| ------------------- | ------------------------------------------------------------------------ |
| Automatic (default) | The smaller of 400,000 tokens and the Registered Context Window          |
| Maximum             | The entire Registered Context Window                                     |
| Custom              | A positive token count up to and including the Registered Context Window |

For every model, **Compaction Threshold ≤ Registered Context Window**. Validate the selected window and threshold together in the form and in the Registry, including after installation overrides. Recompute Automatic and Maximum from the selected window. Reject a custom threshold that exceeds it, even when the provider offers a larger window. For example, choosing a window of 272,000 permits a threshold of 272,000 and rejects 272,001.

The Request Estimate already includes Reply Room, so a request exactly at the threshold still fits. Required inputs can raise the effective threshold only within the available window. Media and provider overflow still reduce available space as in the #1318 amendment.

For example, assume a provider maximum output of 128,000 tokens, no media or overflow, and no adjustment for required inputs or deferred reads. The estimated input includes instructions, tools and history. Reply Room is computed from the available window before applying the threshold.

| Registered Context Window | Setting              | Threshold | Reply Room | Largest estimated input before compaction |
| ------------------------: | -------------------- | --------: | ---------: | ----------------------------------------: |
|                   272,000 | Automatic or Maximum |   272,000 |     68,000 |                                   204,000 |
|                   400,000 | Automatic or Maximum |   400,000 |    100,000 |                                   300,000 |
|                   872,000 | Automatic            |   400,000 |    128,000 |                                   272,000 |
|                   872,000 | Maximum              |   872,000 |    128,000 |                                   744,000 |

## Amendment (2026-12-19, #1933)

[ADR 0245](0245-provider-responses-are-the-only-context-and-output-limits.md) retires Reply Room, the Reply Room table above, Summary Stage output-limit addition (`fit_output`) and inference Request Estimates:

- Registered Context Window is a local planning reference (never blocking dispatch); Compaction Threshold (`Automatic = min(400_000, window)`, `Maximum = window`, `Custom = 1..=window`) is a soft input-token trigger firing when planned input `> threshold` (targeting `offload_target = 70%` without dropping protected items or repeating futile auto-summaries on an unchanged projection).
- Proactive compaction anchors on optional `reported.input_tokens` plus newly added projection delta (lightweight fallback when absent/invalidated) and falls through to ordinary inference if no candidate exists.
- Context Overflow recovery runs per recovery episode through finite stages rather than shrinking the Run's window permanently; `ContextUnreducible` applies only after confirmed provider rejection of the minimal mandatory request.
