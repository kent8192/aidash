# Exposure changes are appended in the conversation, not in the Request Head

Decided on 2026-12-11 (#1487). On the ChatGPT plan route every Load of a tool or Skill changed the start of the prompt, so the next call missed the prompt cache. In the OCR benchmark run 10, the steps after a Load read 0 of 18,002 and 0 of 20,922 input tokens from cache, while steps within one cache identity read 93 to 99 percent. Loaded tools went into the top-level `tools` list, which the provider places before every `input` item (ADR 0016), and loaded Skill bodies went into the instructions (ADR 0011). Either change ended the Stable Prefix.

On routes that support it, a Run now keeps its **Request Head** fixed: everything before the first conversation item, meaning the salt, the instructions with the capability index, and the tool definitions. Each Load or Unload becomes an **Exposure Entry**, an item appended where the change takes effect, right after the tool outputs of the step that made it. Mandatory exposure, Eager bindings and the Discoverable list at Run start form the first head.

## Decision

1. **Mode per Run.** A Run delivers exposure changes either by head rebuild (the behaviour before this ADR) or in history. It is fixed when the Run first builds a request on a supporting route and changes only by the fallback below. A Run that already has a model turn when its route is switched on stays on head rebuild. A route capability, off for every route until its live probe passes, decides the initial mode. A route that fails its probe keeps head rebuild.
2. **Request Head fixed.** The head holds Mandatory exposure, Eager bindings, the tools and resident Skill bodies of the last head rewrite, and a capability index frozen at that rewrite. Load and Unload status is written only in Exposure Entries.
3. **Exposure Entry.** One Entry per step carries the definitions of newly loaded tools, the bodies of newly loaded Skills, "unavailable" notices for Unloads, and "available again" notices for reloads whose definition is still visible. A reload whose definition a head rewrite removed carries the definition again. The Entry is recorded once in the Context Journal and renders from those bytes.
4. **Unload** removes a capability from the Exposure set, so calls to it are refused before dispatch (a Rejected Call). Its definition stays visible until the next head rewrite, so an Unload frees no budget until then.
5. **Budgets** count what the model still sees: the head plus every Entry since the last head rewrite. Only the Exposure set, what the model may call, decides whether a Load can ever fit.
6. **Head Rebase.** A Load that exceeds a budget under that count rewrites the head, without summarizing, from the current Exposure set and a rebuilt index, drops earlier Entries from the Context Projection (they stay in the Context Journal), and then proceeds. It costs one cache miss. Only a Load that does not fit even then is refused with `EXPOSURE_BUDGET_EXCEEDED`.
7. **Compaction** rewrites the head the same way: Mandatory exposure, Eager bindings, currently loaded tools, currently resident Skill bodies and an index rebuilt from the current Discoverable list. ADR 0011's "never dropped by compaction" holds as "restated at the new head".
8. **`cache_identity`** digests the Request Head only. It changes at a head rewrite, a fallback or a route switch, not at a Load or Unload. Loads and Unloads stay in the Context Journal and no Usage Record column is added for them.
9. **Step-level tool changes.** Media intake keeps the tools and sends `tool_choice: "none"` instead of clearing them. Message catch-up keeps the tools and refuses calls it does not permit before dispatch.
10. **Fallback.** If a provider refuses Exposure Entries at runtime, for example with a 400 that names them, the Run rebuilds its head for the rest of its life. The transport reports the refusal as a rejected request whose reason starts with `exposure_entries_rejected` (a 400 naming `additional_tools` on Responses, or the `capability_call` dispatcher on Chat). The refused attempt's Usage Record carries that rejection class, the Run's exposure state records the fallback, and a warning is logged. The request is retried without Entries.

## Routes

- **ChatGPT plan and OpenRouter Responses.** Top-level `tools` is omitted. The first `additional_tools` input item, after the salt and instructions developer item, carries the head tools. Each Entry is an `additional_tools` item with the new definitions plus a `developer` message with Skill bodies and notices. A later `additional_tools` item can redefine a tool but not remove one, which is why Unload is a notice.
- **OpenRouter Chat.** Chat Completions cannot add a tool definition mid-conversation. `tools` holds the Run's head tools and a fixed dispatcher `capability_call(alias, arguments)`. An Entry is a `user` message with the new definitions as text, Skill bodies and notices. The Harness unwraps a `capability_call` into a call of its alias and validates it against the Exposure set and the tool's schema, so a mismatch is a Rejected Call. Entries use role `user` because a `system` message may be hoisted into the head. For Anthropic models, cache breakpoints sit at the end of the head and at the latest message.

## Considered Options

- Keep rebuilding the head and accept the misses. Rejected: it costs most of the cache on Load-heavy Runs.
- Let Unload remove the definition. Rejected: Responses and Chat cannot remove a definition, and faking it would need a head rewrite per Unload.
- Summarize on budget overflow. Rejected: a Head Rebase restates the head and leaves history alone, so no information is lost.

## Consequences

- The Stable Prefix ends where the Request Head or earlier history changes, not at a Load or Unload on in-history routes. ADR 0016's list of identity changes applies to head-rebuild Runs and to head rewrites.
- A route is enabled only after a live probe shows cache reads beyond the head and correct calls to appended tools. Each route has its own switch.
- A Run's history carries Exposure Entries, so the Run keeps its bytes across Loads, and a head rewrite is the only event that rebuilds them.

Amends ADR 0011 and ADR 0016.

Amended by [ADR 0272](0272-retire-deferred-exposure-budgets-and-unload.md) (2026-12-26, #2299): `schema_bytes`, `skill_bytes`, and `capability_unload` are retired. Exposure Entries carry only Loads (`tools` and `skills`), and Head Rebase occurs only on provider-owned tool Loads, Mandatory tool set or schema changes across Topology Migrations, or emergency overflow eviction.
