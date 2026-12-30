---
status: accepted
---

# Prompt caching is on by default for new definitions, and its method follows the route

Decided on 2026-11-07 (#776). This replaces ADR 0019's opt-in. ADR 0019 still describes the marker positions, the pinning per Run and the Cache Mode.

Caching was off in every Run we measured, and one route lost money. Claude read 0 of 10.9M input tokens. GPT-6.1 Terra paid 13.5 % more than it would have with no cache at all, because it wrote 3.03M tokens at 1.25× and never read them. ADR 0019 kept caching opt-in because short Runs pay more, but a 5-minute cache breaks even at two requests and the shortest measured Run made four calls.

A new model definition on an allowlisted OpenRouter Chat route now gets `cache_mode: explicit` when it names no Cache Mode. A new Agent definition gets `prompt_cache: explicit` when it is on Native with a structured Harness Contract and its model accepts breakpoints. As in ADR 0093, the values are written into the definition, and stored definitions and Binding snapshots do not change. `prompt_cache: off` and `cache_mode: none` opt out.

The method is chosen per route. The [live check](../operations/evidence/2026-11-07-prompt-cache-routes/README.md) confirmed each row, first against the routes directly and then with real Runs. In real Runs, Claude and GPT read their whole history on every step and cost 48 % and 46 % less than the same Agent with caching off:

| Route                                                     | Request                                                                                      |
| --------------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| Claude                                                    | `cache_control` at the end of `system` and of history                                        |
| GPT-5.6 and later                                         | The same, plus the previous step's position, plus `prompt_cache_options: {mode: "explicit"}` |
| Gemini, DeepSeek and other routes that cache on their own | No markers                                                                                   |

Every step of a salted Run also sends `session_id`, so the Run stays on one provider. The value is an HMAC of the Tenant and the Run under the Cache Salt Key, because it reaches OpenRouter and its Broadcast destinations. The broker admits only that form, and only `{"mode": "explicit"}` as `prompt_cache_options`.

The method depends on the model, not on the Tenant's Data Protection Level. The check measured the same behaviour with and without ZDR on Claude and GPT, and a modest difference on Gemini.

## Considered Options

- **Keep the opt-in and document it.** Rejected: three settings had to line up and the dashboard offered none of them, so nobody had it on. A default that loses money on a route is also not neutral.
- **Enable it for stored definitions too.** Rejected: registered definitions are immutable, and a pinned Run keeps its bytes.
- **Top-level automatic `cache_control`.** Rejected: it places the breakpoint on the last block, which here is the volatile step message, so every step would write bytes it never reads. The broker rejects it as well.
- **GPT with implicit mode and two markers.** It works, and it needs no new parameter. Rejected as the default: its write also covers the volatile message at 1.25×, and a real step's volatile part may be large. Measured writes per step were 583 against 378.
- **GPT with explicit mode and two moving markers.** Rejected: explicit mode looks up only the breakpoints in the request, so the read stopped at `system` in the check.
- **Markers on Gemini.** Rejected: OpenRouter uses only the last one, and a moving one read nothing. `session_id` alone reads with no write cost, though unevenly: a real Run read 41 % of its input, and 2 of 8 late steps read nothing.
- **A one-hour TTL.** Not taken now. Replaying measured Runs, it cost workers more and saved money only for an Agent that waits a long time. It stays a possible per-Agent option, and the broker would need to admit it.
- **Pinning a host on mixed-host routes.** Not needed: `session_id` held DeepSeek on one host in the check. `provider_route` remains available.
- **Dropping the slug allowlist for a declaration.** Not taken now, although name checks are the largest cause of silent caching faults in published work (arXiv 2610.34817). A wrong declaration would send markers to a route nobody checked, so each prefix on the list waits for a live check.

## Consequences

- The volatile message is resent at full price on every step and sets the ceiling on what a Run can read. It was 2,000 to 3,500 tokens in the real Runs, which read 61 % to 71 % of their input at 9,000 to 15,000 tokens per request. Its share should fall as history grows, which those short Runs did not test.
- Gemini reads unevenly, so its savings cannot be counted on the way Claude's and GPT's can.
- A node with no `[cache_salt]` keys now derives version 1 from `core.secret_key`. No shipped Compose file or Helm chart set a key, so without this a new Native Agent's Run was rejected, and default-on caching could not work out of the box. The derivation is one-way, and changing the secret only causes cache misses. This amends ADR 0016, under which such a node created only Legacy Runs.
- `session_id` is sent on Ordered and Native requests whenever the Run is known, including Runs of definitions stored before this decision. It changes where a request is routed, not what the model sees or any digest. Legacy requests never carry it, since they have no Cache Scope.
- A step without markers on a GPT route, such as a catch-up turn, uses no cache and pays no write. On those routes only explicit mode with no markers really turns caching off, so `cache_mode: none` sends it as well. An omitted Cache Mode keeps a stored definition's bytes, including its implicit writes.
- Compaction costs more with a cache. Removing X tokens from the middle of history makes the provider rewrite the S tokens after it, and later steps save only the read price. That pays back after about 11.5 × S / X steps on Claude Haiku, and 24 × S / X where reads cost 0.05×.
- Claude Haiku 5.5 charges five times the price above 100,000 prompt tokens, counting cached tokens. Caching does not avoid that tier. Keep `context_window` below it where the cost matters.
- `aidash_model_tokens_total` gains a bounded `family` label so a loss on one provider is visible. A cache that fails stays silent otherwise: requests succeed and the bill rises.

## Amendment (2026-11-13, #942)

The volatile step message no longer sets the ceiling on what a Run can read. Each Native call reused all but about 1,780 tokens of the previous one, and that gap was the step message rebuilt at the end of every request. Its content is now split in two:

- **Bookkeeping**: `agent_state` without the step counter, turn instructions, deferred reads, read instructions, open markers, the Harness requirements of a structured contract, and the page counts of the workspace observation and Run messages (counts name no entry and change only when entries arrive). It carries no evidence. It is recorded in the Context Journal as a step state only when it differs from the last one, and it is sent at the position where it was recorded. A notice at 80 % and at 90 % of `max_steps` replaces the step counter, which changed every step.
- **Evidence**: workspace observation entries and Run messages. Like a tool result, each new item is appended once and is kept until offloading or compaction removes it. The budget admits items when they are appended and never trims them afterwards; a refused item is left out of that request.

Semantic memory, declared step sources and the other per-step keys stay in the volatile message, which is now sent only when it has content; an absent source (a null value) is left out. Any trailing message drops out of the cached prefix at the next step, because that step's assistant turn takes its place, so a step with nothing volatile sends none. The per-step workspace observation leaves out the observing Run's own events (`data.run_id`): its history already holds them, and as evidence they would be new every step and never leave history. Semantic memory content is never journaled, and its per-step recheck fails the step instead of marking a revoked hit. Evidence follows tool results when authority changes: Research evidence revoked later renders as the ADR 0046 placeholder, which edits history and breaks the cache from that position. That is rare and correct. The workspace entries and Run messages appended so far carry no Research evidence, and like `workspace_observe` and `workspace_read` results they stay in history when a read changes.

## Amendment (2026-11-21, #1068)

With Native the only Projection Version (ADR 0144), every Run is salted and every step sends the Sticky-routing id; "Ordered and Native" and "salted Runs" now mean every Run. A side-by-side probe confirmed that the id keeps a Native Run on one ZDR provider: 91.6 % of input read from cache, against 0 % for the same task on Legacy.

## Amendment (2026-11-29, #1188)

The ChatGPT plan route (Sign in with ChatGPT, `api.openai.com/v1`) gets its own row in the table:

| Route        | Request                                                                                                                                                                                                                           |
| ------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| ChatGPT plan | No markers. The Tenant Cache Salt and the instructions go in a leading `developer` message, and `instructions` is sent empty (ADR 0016 amendment). The Sticky-routing id goes in a `session-id` header and in `prompt_cache_key`. |

**Measurements.** Each Run replays the same skill-writer task on gpt-6.2-sol and is cut off at 25 model calls. The evidence is in #1188. The last column counts calls from the second one on. The median call took 9.9 s with this change and 6 concurrent Runs, against 21.2 s before. Those Runs also produced shorter outputs (a median of 130 tokens against 934), so this shows no slowdown but does not measure the header's effect on latency.

| Request                                                      | Runs (alone / concurrent) | Cache ratio   | Calls reading at least the previous input − 1,024 |
| ------------------------------------------------------------ | ------------------------- | ------------- | ------------------------------------------------- |
| Before: top-level instructions, no key                       | 2 / 6                     | 11.0 / 20.2 % | 0 %                                               |
| `prompt_cache_key` in the body only                          | 1 / 6                     | 15.8 / 13.2 % | 0 %                                               |
| Instructions in a leading `developer` message                | 1 / 4                     | 10.9 / 23.5 % | 0 %                                               |
| `developer` message, `session-id` header, `prompt_cache_key` | 1 / –                     | 90.2 % / –    | 91.3 %                                            |
| The same, from this change's binary                          | – / 6                     | – / 92.7 %    | 97.8 %                                            |

The [acceptance check for #1188](https://github.com/kent8192/aidash/issues/1188#issuecomment-7254542292) starts at call **three**. With the header and key, 20/22 calls (90.9 %) in the solo replay and 129/132 (97.7 %) across six concurrent Runs read at least the previous input minus 1,024 tokens. Both cleared the 90 % threshold and the 85 % cache ratio threshold. The capped replays did not validate a complete Skill. That check requires an uncapped writer Run and the baseline output validator.

The measurements show two separate causes.

- **Instructions are never cached.** From GPT-6.2 on, OpenAI appends top-level `instructions` after `input` and never caches them, so every request left a never-read tail of exactly 5,337 tokens, the size of the instructions. Moving them into the first `input` item cut that tail to about 95 tokens.
- **Requests land on the wrong machine.** A Run's requests reached machines that did not hold the previous call's cache entry unless each request named the Run in a `session-id` header. The plan endpoint answers with Codex's routing headers (`x-codex-turn-state` and `__oailb` cookies), and Codex's client says the backend derives cache affinity from `session-id`. A body `prompt_cache_key` alone did not route.

The backend rejects `prompt_cache_options` with 400 on gpt-6.2-sol. Markers are not needed in any case, because implicit mode already writes at the end of the latest tool response.

Not taken:

- **Replaying the routing cookies.** The bar was reached without them.
- **Echoing `x-codex-turn-state`.** Its contract, including what counts as one turn, is not published.
- **A WebSocket transport with `previous_response_id`.**

The Sticky-routing id now reaches OpenAI on this route as well as OpenRouter. It stays the opaque HMAC of the Tenant and the Run.

## Amendment (2026-12-22, #2133)

With Task Models (`model: null`, #1154) and `Tenant Configurator`, writing `prompt_cache: "explicit"` only when an Agent pins an allowlisted model left Task Model Agents and `Tenant Configurator` without cache breakpoints, while forcing `"explicit"` rejected Runs whenever a person chose a model without explicit breakpoint support. Furthermore, [ADR 0203](0203-native-prompt-cache-goals.md) assigns prompt cache optimization to the Harness rather than to Agent behavior versioning.

- **Omitted means enabled; `"off"` opts out.** An Agent definition that omits `prompt_cache` follows its effective model's Cache Mode at runtime: Aidash emits explicit cache breakpoints when the Run's resolved model `accepts_cache_breakpoints()`, and otherwise runs without breakpoints. Setting `"prompt_cache": "off"` disables Aidash-placed breakpoints. `"off"` does not disable provider-side automatic caching (such as ChatGPT plan or Gemini) and does not remove the Tenant Cache Salt or Sticky-routing id; the UI states this explicitly.
- **No `"auto"` string; `"explicit"` accepted on read only.** New Agent definitions omit `prompt_cache` rather than writing `"explicit"` or introducing a new `"auto"` literal (keeping PostgreSQL's Agent validator compatible without rewriting existing definitions). Stored definitions that already carry `"prompt_cache": "explicit"` continue to read as enabled so recently registered Agents do not break, while new registrations reject `"explicit"`.
- **Single runtime resolution and Cache Diagnostic attribution.** Breakpoint emission is resolved once after the Run's effective model (fixed or Task Model) is known, preserving existing rules: no breakpoints on catch-up or media-deferral steps, aligned summary continuation caching, and no OpenRouter-only controls on Keyless or Plan Connection routes. Removing the hard `require_prompt_cache` refusal is paired with recording the resolved cache decision and reason (`markers`, `provider_automatic`, `unsupported`, `off`) in the attempt's Cache Diagnostic (ADR 0203) so silent cache loss remains observable.
