# In-history exposure probe (#1487, ADR 0188)

Status: `or-responses` was checked on 2026-12-22 and failed, see
[the result](../2026-12-22-openrouter-responses-probes/README.md#in-history-exposure-1487).
The other routes are owed: this probe has not been run against them. Every route
in `IN_HISTORY_EXPOSURE_ROUTES` (`crates/aidash-domain/src/model.rs`) stays
empty, so every Run keeps rebuilding the Request Head on each Load and Unload,
until a route's arms pass.

## What it checks

`probe.py` replays three requests per arm against one wire route. All three
share the same Request Head bytes (salted instructions, head tools).

| Step | Request                                                                      | Pass criterion                                                                                                                                            |
| ---- | ---------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1    | Head and task                                                                | Baseline. Records prompt and cached tokens.                                                                                                               |
| 2    | Step 1 plus a tool turn and one Exposure Entry that defines `lookup_invoice` | Cached tokens cover at least 80 % of the step-1 prompt, so the head did not move.                                                                         |
| 3    | Step 2 plus an instruction to call the appended tool                         | Cached tokens exceed step 2 and the step-1 prompt (the Entry is inside the cached prefix), and the model calls `lookup_invoice` with `number = INV-4217`. |

For `or-chat` the call goes through `capability_call(alias, arguments)`; the
probe unwraps it the way the Harness does. For an `anthropic/` model the report
also states whether the cache read extends beyond the head, which proves the
Entry (a `user` message) was not hoisted into the system prompt (decision 15).

## Arms

| Arm                                                   | Route                           | Wire shape probed                                                                                             |
| ----------------------------------------------------- | ------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| `chatgpt-astra`, `chatgpt-luna`                       | ChatGPT plan                    | Developer lead item, then `additional_tools` (namespaced `aidash`), Entry as `additional_tools` + `developer` |
| `or-responses-terra`                                  | OpenRouter Responses            | Same, with flat function tools                                                                                |
| `or-chat-haiku`, `or-chat-sonnet`                     | OpenRouter Chat, Anthropic      | `tools` = head tool + `capability_call`, system and latest-message `cache_control`                            |
| `or-chat-deepseek`, `or-chat-gemini`, `or-chat-terra` | OpenRouter Chat, other families | Same without markers                                                                                          |

## Running

```
OPENROUTER_API_KEY=... python3 -I probe.py results.jsonl or-chat
CHATGPT_ACCESS_TOKEN=... CHATGPT_ACCOUNT_ID=... python3 -I probe.py results.jsonl chatgpt
python3 -I probe.py --dry-run or-chat-haiku      # prints the request bodies only
```

The output is one JSON line per call (tokens, cached tokens, calls) and one
verdict line per arm. Prompts and credentials are never written.

## Open points the probe must settle

1. The exact `additional_tools` item shape on the ChatGPT backend. The probe and
   the encoder follow pi-ai's `openai-codex-responses`: `{"type":
"additional_tools", "tools": [...]}`. The `aidash` namespace wrapper around
   the tools matches how top-level tools are sent today, so calls keep their
   `namespace`; if the backend refuses a namespace inside `additional_tools`,
   the flat form is the alternative.
2. Whether a second `additional_tools` item with the `aidash` namespace keeps
   the head tools callable, or replaces the namespace wholesale. A failed step 3
   for a head tool would show it.
3. The header names and endpoint of the ChatGPT arm are unverified.
4. Whether OpenRouter forwards `additional_tools` to the upstream provider on
   `or-responses`, and a refused item surfaces as a `400` that names it (the
   transport maps that to `exposure_entries_rejected`).
5. Chat families: whether the `capability_call` arguments are well-formed
   without a schema for the appended tool, and whether OpenRouter hoists the
   `user` Entry on any family.
