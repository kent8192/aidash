---
status: partially superseded by ADR-0227
---

# 0169. Keep Reply Room and record actual inference usage

> Partially superseded on 2026-12-19 by [ADR 0227](0227-provider-responses-are-the-only-context-and-output-limits.md) (#1933): Reply Room and `fit_output` (`window - estimated_input`) are retired; ordinary inference omits `max_output_tokens`, and `provider_max_output_tokens` stays catalog-fetched metadata (optional for Keyless). Surviving rules of this ADR remain in force: MCP Sampling honors `maxTokens` and disables reasoning, Memory uses the Agent's reasoning effort, BYOK/Plan/Federation record actual provider usage without worst-case token reservations, Workbench retains its limits, and timeouts and Money Budgets continue to bound execution.

Accepted on 2026-11-29.

Reasoning and visible output share the provider's completion allowance. During memory extraction, reasoning consumed the configured allowance before the model finished its JSON. Truncating an Agent step discards work and lowers quality while its reasoning still incurs cost.

Every model records its provider's maximum output. OpenRouter registration imports the catalog value. A Keyless model supplies its endpoint's value. Each request uses the smaller of that maximum and the context window remaining after its estimated input. Compaction starts when the room left would fall below Reply Room, a quarter of the effective window up to the provider maximum. A reply may consume more than Reply Room.

Agent steps, catch-up, the Summary Stage, memory and auxiliary calls use this rule. MCP sampling additionally respects the requesting server's maximum and disables reasoning. A BYOK call is no longer refused for exceeding a configured output limit. Memory uses the Agent's reasoning effort, superseding the lowering to low from #1135. Plan and Provider Credential calls accept provider-reported usage. The provider maximum, remaining window, request timeout (900 seconds by default), stream stall timeout (120 seconds by default) and money Budgets bound execution.

Worst-case token reservations predict neither actual usage nor spend precisely enough for admission. Record provider usage and cost for each attempt. Federation binds each attempt to its authorized model and records the reported usage. Generation policies and memory operations retain their call and lifecycle controls. Workbench tests retain their input, step, duration, concurrency and retention limits.

This supersedes the optional generation token budgets in the 2026-11-19 amendment to ADR 0143. Its Soft and Hard Limits continue to apply to recorded spend.
