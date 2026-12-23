---
status: proposed
---

# OpenRouter Responses API parity and per-family default promotion

Proposed on 2026-12-22 (tracked in #2138 and #2139). Extends [ADR 0103](0103-provider-tools-are-outside-the-research-contract-and-need-only-catalog-approval.md), [ADR 0115](0115-prompt-caching-is-on-by-default-and-its-method-follows-the-route.md), and [ADR 0188 (exposure entries)](0188-exposure-changes-are-appended-in-the-conversation-not-in-the-request-head.md).

OpenRouter Provider Credential models currently default to `wire_api: chat`. OpenRouter's Responses API (`wire_api: responses`) is required for Responses-only Provider tools (ADR 0103) and for native `additional_tools` Exposure Entries (`ExposureRoute::OpenRouterResponses`, ADR 0188). Today, however, `responses` cannot serve as the default because the OpenRouter Responses adapter (`crates/aidash-integrations/src/inference/responses.rs` and `crates/aidash-domain/src/provider/responses.rs`) rejects `cache_breakpoints` and `ContentPart::Audio`, the Credential Broker (`enterprise/crates/aidash-broker/src/policy.rs`) rejects Responses audio, `ModelConfig::explicit_cache_by_default()` matches Chat only, and live cache behavior on OpenRouter Responses (`#1199` and per-family breakpoint support) is unverified.

## Proposed Decisions

- **Close OpenRouter Responses adapter and broker parity gaps.**
  1. Propagate explicit cache breakpoints and `input_audio` encoding through `crates/aidash-domain/src/provider/responses.rs` and `crates/aidash-integrations/src/inference/responses.rs`, setting `Inference.cache_breakpoints` in `call_context` when active and respecting provider-specific breakpoint placement rules (including tool-call / `function_call_output` history shapes).
  2. Extend `enterprise/crates/aidash-broker/src/policy.rs` (`responses_input`) to admit validated `input_audio` parts and verified breakpoint placements while preserving ADR 0103 and ADR 0229 closed-shape enforcement.
  3. Extend `ModelConfig::validate_wire_api()` and `ModelConfig::explicit_cache_by_default()` to permit verified OpenRouter Responses routes rather than unconditionally rejecting `CacheMode::Explicit` or audio input on Responses.
  4. Update Web model registration (`web/src/openrouter-model-picker.tsx`, `web/src/task-model.ts`) so an explicit `chat` choice is serialized distinctly from an omitted "server default".
- **Live probe gate before promoting any model family.**
  - Before promoting `wire_api: "responses"` as a registration default for a model family (Anthropic Claude, OpenAI GPT-5.6+/6.x, Google Gemini, etc.), run live multi-step Agent Run probes verifying all of:
    1. Tenant Cache Salt and instruction prefix placement (`#1199`, `lead_with_instructions`, ADR 0016).
    2. Multi-step tool call → `function_call_output` → next inference prompt cache reuse parity with OpenRouter Chat (no silent regression or uncached write premium, ADR 0115 bar).
    3. Streaming, reasoning replay, structured output, reported usage/cost accuracy, Broker + Data Protection enforcement, and Provider tool replay.
    4. `input_audio` acceptance for audio-capable models.
    5. `ExposureRoute::OpenRouterResponses` (`additional_tools` Exposure Entries, ADR 0188 / `#1487`).
- **Per-family / capability-based registration default, pinned per model version.**
  - `apply_definition_defaults` writes `wire_api: "responses"` for new OpenRouter Provider Credential models whose family and declared modalities pass the live probe gate above.
  - Model families or audio-capable models where OpenRouter upstream does not meet parity automatically pin `wire_api: "chat"` at registration time.
  - Never switch `wire_api` implicitly mid-Run (ADR 0103). When live probe evidence is recorded in an amendment to this ADR, its status moves from `proposed` to `accepted` with the exact promoted family table.

## Considered Options

- **Promote `wire_api: "responses"` unconditionally for all OpenRouter models now.** Rejected: OpenRouter's Responses API may not support block-level `cache_control` on Anthropic Claude (while top-level automatic caching was already rejected by ADR 0115) and audio support is unverified. A default that regresses cache cost is not neutral (ADR 0115).
- **Require every major model family to pass before promoting any family.** Rejected: upstream differences on one provider family should not hold back families (such as GPT-5.6+/6.x) that pass full parity and benefit from native `additional_tools` and Provider tools.
- **Leave `wire_api: "chat"` as the permanent default indefinitely.** Rejected: Provider tools and native Responses `additional_tools` Exposure Entries live on Responses; gating promotion on per-family live probes gives a clear, safe path to migrate verified families.

## Consequences

- Media route approval digests include `wire_api`; registering a new model version on `responses` requires fresh verified media route evidence rather than reusing a `chat` digest.
- Until live probes pass for at least one family, `wire_api` remains tracked in the Issue-linked temporary allowlist of ADR 0249.
- `ExposureRoute::OpenRouterResponses` and `WireApi::Responses` share the same per-family evidence base.

## Amendment (2026-12-23, #2139): defaults in use before the gate is complete

Registration already writes the defaults below. They rest on calls through the adapter and the Credential Broker, recorded in [the probe record](../operations/evidence/2026-12-22-openrouter-responses-probes/README.md). The first matching row decides.

| Model ID prefix                | Default `wire_api` | With `audio` declared | `cache_mode` | Reason                                    |
| ------------------------------ | ------------------ | --------------------- | ------------ | ----------------------------------------- |
| `anthropic/claude-sonnet-5.6`  | `chat`             | `chat`                | `explicit`   | Tenant Cache Salt not established         |
| `anthropic/claude-`            | `responses`        | `chat`                | `explicit`   | At parity; audio not offered              |
| `openai/gpt-5.6`               | `responses`        | `chat`                | `explicit`   | At parity; audio not probed               |
| `openai/gpt-6.3-astra`         | `responses`        | `responses`           | `explicit`   | At parity, audio included                 |
| `openai/gpt-6`                 | `responses`        | `chat`                | `explicit`   | At parity; audio not probed               |
| `google/gemini-3.1-flash-lite` | `chat`             | `chat`                | not written  | Tenant Cache Salt not established         |
| `google/gemini-3`, `gemini-4`  | `responses`        | `chat`                | not written  | At parity; Responses refuses AAC and FLAC |
| Anything else                  | `chat`             | `chat`                | ADR 0115     | Not probed                                |

- A definition that names `responses` with an AAC or FLAC media route is refused at registration, because OpenRouter's Responses API refuses both formats on every model.
- A definition that names no `wire_api` and carries a `compression_opt_out` approval gets `chat`, the API its digest was computed for.
- A definition that names `responses` for a family outside the promoted rows gets no `cache_mode: explicit` by default.
- `ExposureRoute::OpenRouterResponses` failed its probe and stays disabled. OpenRouter requires a `role` on `additional_tools`, and GPT models rewrite the cached head after an Entry.

This ADR stays `proposed` while #2139 is open. The gate asks for live Agent Runs, and no paid Run through a real server and worker has been measured. The Tenant Cache Salt of the two `chat` exceptions and media inside tool results, in the shape Aidash sends, also remain to be measured.
