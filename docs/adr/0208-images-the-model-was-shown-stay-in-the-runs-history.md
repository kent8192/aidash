# Images the model was shown stay in the Run's history

Decided on 2026-12-11 for [#1512](https://github.com/kent8192/aidash/issues/1512). This amends ADR 0053 and the selected media rule in ADR 0146.

A Run keeps each image or audio clip at the result or Run message that introduced it. The next inference and later inferences use that same position. The Context Journal keeps a reference with the source identity, digest and display name. Each request resolves bytes under the Run's current authority. Compaction removes references with the turns it folds. Summary, Goal judging and other text-only uses of Run history receive metadata and omission text.

Codex stores `view_image` as an `InputImage` inside `FunctionCallOutput`. Its context manager includes that item in later prompts and substitutes `[image unavailable]` if it cannot recover the image. Claude Code's Read tool puts images and PDF content inside `tool_result`. Those blocks remain available in later turns and can accumulate until compaction. [Codex view_image implementation](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/handlers/view_image.rs) · [Codex prompt history](https://github.com/openai/codex/blob/main/codex-rs/core/src/context_manager/history.rs) · [Claude Code Read reports](https://github.com/anthropics/claude-code/issues/30542)

The ChatGPT plan's Codex Responses transport carries tool media inside the `function_call_output.output` array. Chat Completions and OpenRouter Responses put one user message immediately after the producing turn's tool results. The OpenRouter Responses transport's inline tool output support is unverified. Media from a Run message goes inside its evidence message. Chat cache breakpoints go on text parts. [Responses input schema](https://developers.openai.com/api/reference/resources/responses/methods/create)

Current intake has first claim on the request's remaining context, the worker's media memory budget, and the optional Registry `max_images_per_request` field. A missing field leaves count uncapped. If older media cannot fit, the Run replaces the oldest references with text and saves how far the replacement reached. Each eviction covers at least a quarter of the active residents, rounded up, to reduce changes to the cached prefix. A subsequent read gets its own history position. Lost source access or an unsupported model format also produces text at the original position.

## Amendment (2026-12-19, #1933)

[ADR 0227](0227-provider-responses-are-the-only-context-and-output-limits.md) extends Media Omission to oversized Agent-selected media in the current turn after older history and older media are reduced: Aidash retains a contiguous leading prefix and replaces trailing items in place with Media Omission, separating `Delivered`, `Omitted` and `Deferred` states so omitted items never count as Media Delivery (ADR 0211) and never silently reappear. Human-sent Run Message media keep existing deferral and delivery guarantees.
