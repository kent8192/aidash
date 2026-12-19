---
status: accepted
---

# Provider responses are the only context and output limits; proactive compaction anchors on reported input tokens

Decided on 2026-12-19 for [#1933](https://github.com/kent8192/aidash/issues/1933). This supersedes [ADR 0017](0017-request-estimates-pin-a-calibration-snapshot-per-step.md) (inference request estimation) and [ADR 0169](0169-reply-room-and-provider-output.md) (Reply Room and output-limit calculation), and amends [ADR 0005](0005-capability-tokens-are-the-only-broker-authentication.md), [ADR 0018](0018-usage-records-keep-unknown-distinct-and-count-cache-once.md), [ADR 0125](0125-compaction-offloads-to-the-context-journal-and-no-model-decides-what-is-kept.md), [ADR 0146](0146-a-limit-names-what-it-protects-counts-at-its-scope-and-says-so-when-hit.md) and [ADR 0208](0208-images-the-model-was-shown-stay-in-the-runs-history.md).

## Context

In live OCR testing (#1819), a Run on a 272k-window model issued 20 `file_read(page_image)` calls in one turn. Tool-time `check_model_media_headroom` checked only static prompt headroom and admitted all 20 calls; the next step then failed locally with `ContextUnreducible` and paused the Run permanently because `image_token_allowance` (`4096 + ceil(byte_len / 256)`) reserved over 100k tokens and the uncalibrated byte fallback (~4.6× actual tokens, since image-bearing calls never produced calibration samples and #1022 had retired `ModelConfig.request_estimator`) pushed the local estimate over the window.

Provider token-counting APIs cannot solve this across Aidash's transports: ChatGPT Plan OAuth cannot call `/v1/responses/input_tokens`, OpenRouter has no preflight count endpoint, and Keyless endpoints have no standard count route. Only the provider executing the request knows its true tokenization, image tiling, framing and remaining output space.

## Decision

1. **No local estimate may block dispatch.** Remove inference `RequestEstimator`, `EstimateSnapshot`, `TokenEncoding` (the embedded `o200k_base` and `gemma4` files), the calibration tables (`estimate_calibration*`), inference `image_token_allowance`, tool-time `check_model_media_headroom`, Harness preflight `ensure_fits`, and OpenRouter route exclusion by `estimated_total_tokens()` (`RouteReason::ContextTooLong`).
   - Keep non-inference sizing independent and deterministic per Run so prefix caches and reproducibility do not drift: `file_read` (`window_read_bytes`) and Reference Document full-versus-TOC delivery use fixed byte rules (reporting bytes rather than estimated tokens in the TOC), and Drive embedding cost estimation (`semantic.rs`) is decoupled from inference.
   - Leave historical Usage Records untouched; new Usage Records omit estimate fields while keeping unreported provider values `unknown`, never zero (ADR 0018).
2. **Proactive compaction anchors on provider-reported input tokens.** Retire **Reply Room**. Redefine **Registered Context Window** as a local planning reference; it never blocks sending a request, and if a provider accepts input larger than the registered window, Aidash accepts the response and records its reported usage.
   - **Compaction Threshold** (`Automatic`, `Maximum`, `Custom`) becomes a soft input-token trigger evaluated as `last_reported_input_tokens` (using optional `reported.input_tokens`, never a zero-defaulted field) plus a lightweight delta of items added to the Context Projection since that inference (newly appended assistant output that will be replayed, tool calls, tool results, messages, Exposure Entries and new media — never double-counting already-sent items, replayed images or reasoning).
   - When no valid anchor exists (first step, missing/unusable usage such as a silent Keyless endpoint or provider-tool aggregate, or immediately after compaction, Summary, Head Rebase, model/route switch, Media Omission, redaction or Independent Reading switch), evaluate the soft trigger from a lightweight projection-byte plus coarse media heuristic.
   - Soft compaction never pauses a Run for context size: if no eligible compaction candidate exists or an automatic Summary does not shrink the projection, execution proceeds to ordinary inference. Only provider rejection after minimal reduction produces `ContextUnreducible`.
3. **Separate provider rejections and manage recovery per episode.**
   - Distinguish **Context Overflow** (input exceeded window) from typed **`provider_input_too_large`** (payload size rejection; a bare HTTP 413 does not run Summary calls) and from mid-generation window exhaustion (such as Claude `model_context_window_exceeded`, which is an accepted partial response whose usage is recorded and whose incomplete tool calls are never executed).
   - Track recovery per **recovery episode** rather than permanently shrinking the Run's effective window across later steps. Record rejected projection and media shapes, never resend an identical shape, require concrete reduction matched to the rejection cause, and ensure media reduction reaches a single item within the allowed attempts. Reset the episode on an Accepted Response or new valid input. Summary Allowance stays independent.
   - Verify OpenRouter's `transforms: []` / `context-compression` opt-out so providers never silently drop mid-context messages or media and invalidate delivery evidence.
4. **Current-turn Media Omission and delivery state separation.** Amend ADR 0208 so that when Agent-selected media from the current turn still trigger `ContextOverflow` or `provider_input_too_large` after all older history and older media are reduced, Aidash keeps a contiguous leading prefix and replaces trailing items in place with **Media Omission** (`Delivered`, `Omitted` and `Deferred` are distinct states).
   - Omitted items never count as **Media Delivery** (preserving ADR 0211 evidence rules for Work Queue items and OCR) and do not silently reappear on later turns; rereading creates a new history anchor.
   - If a single Agent-selected media item is rejected alone, replace it with a Media Omission stating that the provider rejected that item as too large so the Agent can try another path (text extraction, smaller range or lower resolution) rather than looping. Pause with `ContextUnreducible` only when the provider still rejects the minimal mandatory request without optional media.
   - Human-sent Run Message media keep existing deferral and delivery guarantees (`media_intake`) instead of silent or unilateral omission.
5. **Omit `max_output_tokens` on ordinary inference and type Broker capability limits.**
   - Remove `fit_output` (`window - estimated_input`) across Run steps and all auxiliary `Model Call`s, including `external_agent`'s legacy 1,200-token cap.
   - Keep `provider_max_output_tokens` populated automatically from provider catalogs (optional for Keyless) as model capability metadata, without sending it as a wire cap on ordinary inference.
   - Omit `max_output_tokens` / `max_tokens` on ChatGPT Plan, OpenRouter, Keyless and ordinary Enterprise Broker inference so providers allocate output from their true remaining window and avoid false `actual_input + provider_max_output_tokens > window` 400 rejections. Keep explicit output caps only where required by a protocol or probe (such as MCP Sampling `maxTokens` and `decision_discovery = 1`).
   - Amend ADR 0005 so Broker Capability Tokens distinguish `Capped(n)` (wire field strictly required and bounded by `1..=n`) from `ModelDefault` (explicitly signed to omit wire output limits, rejecting any injected cap). Finite-cap capabilities never permit wire omission; misuse under `ModelDefault` stays bounded by short token expiry, model and ZDR pinning, and Money Budgets.

## Considered Options

- **Keep local token estimation using provider tokenizer APIs.** Rejected: ChatGPT Plan OAuth and OpenRouter do not expose preflight token-counting endpoints, and sending multi-megabyte media payloads to a count endpoint during compaction loops adds prohibitive latency and bandwidth.
- **Keep embedded tokenizers (`o200k_base` / `gemma4`) as a hard gate.** Rejected: local tokenizers cannot model provider image tiling, chat templates, reasoning overhead or unlisted models, and #1022 had already disconnected `ModelConfig.request_estimator`.
- **Generalize tool-less `media_intake` batching for oversized Agent-selected media.** Rejected: interim tool-less turns break ADR 0208's in-place history model and churn cached prefixes, whereas leading-prefix delivery plus explicit trailing Media Omission lets the Agent work on visible pages immediately and reread the rest normally.
- **Allow Enterprise Broker to accept omitted `max_output_tokens` on existing finite capabilities.** Rejected: weakening a finite signed capability lets a caller exceed the authorized cap whenever the provider default is higher (violating ADR 0005). Typing `Capped(n)` versus `ModelDefault` preserves finite caps without reintroducing `input + max_tokens > window` rejections.

## Consequences

- Requests that a provider can accept are never blocked by local token overestimates; OCR batches like #1933 dispatch directly and degrade gracefully if the provider rejects them.
- Model registration drops manual `provider_max_output_tokens` requirements where no catalog exists and clarifies that `Registered Context Window` is a planning reference rather than a spending or disclosure ceiling.
- If a specific OpenRouter upstream ever truncates on omitted `max_tokens` due to a low provider fallback, that route can be handled as an explicit route-level exception rather than restoring `fit_output`.
- Existing Usage Record migrations keep historical rows intact while making estimate columns nullable for new rows.
