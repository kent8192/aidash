# Context projection

Aidash sends each Run's context as native model messages. It scopes the
prompt cache to the [Workspace](workspaces.md) and keeps each Run's
conversation separate. The model receives the Task's current Goal.
The Board and conversation use the same [Messages](shared-tasks.md#messages-and-the-board).

## Model requests

A Run step sends the following messages in order.

1. The system message carries the Workspace cache salt, the
   [Harness Contract](harness-contract.md), and pinned instructions.
2. The user message carries the Run's identity, Task, reference documents,
   and execution summary as separate text parts.
3. Each Model Turn has an `assistant` message with its `tool_calls`.
   Each result follows as a `tool` message with the same `tool_call_id`.
   Human answers and media observations appear as user messages.
4. New evidence and media appear when available. Direct questions,
   mentions, and summaries of unread Board changes reach the next turn
   separately from tool results.

Compaction, Dreaming, media checks and MCP sampling use Native
Model Calls. The Model Call owns its Inference Attempts and records the
digest of the request and its usage.

Everything derived from data is wrapped in a provenance envelope,
`{"source", "provenance", "revision", "trust": "data", "content"}`: attachments,
tool results, media observations, the question a Human answer replies to, the
step's volatile content and the text labels of its media parts. Only the Human
answer itself is unwrapped. Data never enters `system`. Request budgeting
reserves the enveloped size of media labels before it bounds the snapshot.

The Context Journal records one `assistant` event for each accepted
response before its first tool result. The event includes the response
text and tool call IDs. A final answer is a Model Turn without calls.
Only the [Goal Judge](goals.md) can establish Task completion.

Unless the model sets `reasoning_passback: false`, later requests resend
the provider's reasoning unchanged. Chat uses `reasoning_details` or
plain reasoning text. Responses places reasoning items before the turn's
output. A turn recorded at or after a revoked or expired result omits its
reasoning. Routes that require the field get an empty string. Compaction
discards reasoning outside the protected recent turns. A Journal export
always omits reasoning.

When a previous call waits for input or defers its result, the rendered
assistant message omits calls that never ran. A response with no text
or executed calls contributes no Model Turn. When the citation check
withholds text, the turn keeps only its calls. Validation rejects an
incomplete Model Turn before sending the request.

### Compaction

The history of a Run only grows at its end. It is compacted all at once, by
whole Model Turns, in two cases:

- **It is large.** The provider counted 80,000 input tokens in the last
  request, or the history has 320,000 bytes. For a model whose
  `context_window` is below 128,000 tokens, the limits are 5/8 of the window
  and four bytes for each of those tokens. The newest eight turns stay, or as
  many of them as fit in 24 KiB, but at least two. Nothing happens while this
  would remove less than 1/8 of the byte limit.
- **The provider refused the request as too large.** The first retry keeps the
  same turns, cuts each result in the newest turn to 32 KiB and all others to
  4 KiB. The second one keeps only the newest turn and cuts its results to
  4 KiB. The Run fails when the request is refused a third time or cannot get
  any smaller.

Older turns are replaced by one `execution_summary` attachment behind the Task.
Code writes it, so no model is called. It lists the changes the Run made and,
separately, its other calls and notices, each with short arguments and
results. Either list has at most 7 KiB and drops its oldest entries. Files,
Artifacts and Messages stay as they are. Answers of a person stay in the
history word for word.

A cut result keeps its call id and `status`. Its `data` has the beginning and
the end of the original and `cut_from_bytes`.

When a request carries cache breakpoints, the history breakpoint sits on the
last history message, or on the last attachment when there is no history.

## How much of a Task description reaches the Agent

A Task can store a description of up to 64,000 UTF-8 bytes. A Native Agent
can receive only the beginning of it, even on the first step. Put essential
instructions first. For long source material, give the Agent a file it can
read and tell it which parts to check.

Aidash budgets the serialized `identity` and
`task` together. It uses the smaller of two byte counts, rounding down
at each division.

- The Stable Prefix snapshot quota is `context_window / 4`, using the
  selected model's registered window. The provider's output limit does
  not enter this calculation.
- If `H` bytes remain after fixed content such as instructions, tool
  definitions and Reference Documents, the second limit is
  `(H - H / 4) / 2`, about three eighths of that space.

Allow for the other Task fields, identity and JSON escaping before sizing
the description. A window of 200,000 gives at most 50,000 bytes for the
whole snapshot. In one Run, a 53,000-byte description reached the model
as 26,515 bytes including the truncation marker. With the same Agent
instructions and a window of 512,000, all 53,000 bytes arrived. Larger
fixed inputs can reduce the available space even at the same window.

When the snapshot is too large, Aidash can shorten a long description
repeatedly. Each cut keeps about half its bytes up to a character boundary
and appends `… [truncated]`. The request flag `snapshot_truncated` can
also refer to other fields. It does not identify which text was cut.

The stored Task stays intact. The Requester can inspect the full Task
at `GET /api/workspaces/{ws}/tasks/{task_id}`.

## Cache Salt Key

Run step requests start `system` with
`aidash-cache-scope:v{version}:{hex}`. Aidash computes `hex` with HMAC-SHA256 over the
Workspace ID using the deployment's Cache Salt Key and keeps 128 bits.
Each Workspace has a distinct cache prefix. Configure the key in the
deployment settings.

```toml
[cache_salt]
current = 1

[[cache_salt.keys]]
version = 1
secret = "${AIDASH_CACHE_SALT_KEY_V1}"
```

Use a random secret distinct from the provider API key. If no keys are
configured, the deployment derives version 1 from `core.secret_key`.
To rotate the salt independently, add a key version and change `current`.
New Runs use the new prefix. A Run keeps the version of its first request
while that version is configured. A Worker does not start without a key.
The OpenRouter adapter adds the salt just before sending. Request
metadata, compaction input, logs, and diagnostics show only the key version.

## What stays stable

The Stable Prefix holds the system message, Run-stable attachments and
the history. Consecutive steps reuse the prefix through earlier unchanged
messages.

The following changes end the shared prefix.

- [Compaction](#compaction).
- A change to the task, the instructions, or a loaded Skill body.
- Run-message catch-up and media-intake turns, which narrow or clear the tools.
- Fixed content that changes how much of the
  [Task description](#how-much-of-a-task-description-reaches-the-agent)
  fits in the snapshot.
- A different tool set.

[Workspace Memory](workspaces.md#memory-and-dreaming) enters the conversation
only after an explicit `memory_lookup` call. Run startup and recovery never
inject notes, titles, or index summaries. Reusing a result requires a fresh
check of Workspace access and source availability.

## Prompt caching

Prompt caching is on by default under [ADR 0115](../adr/0115-prompt-caching-is-on-by-default-and-its-method-follows-the-route.md).
The model definition specifies how its route caches. An Agent can opt out.

A model version declares its caching behavior with `cache_mode`.

| `cache_mode`      | Meaning                                                                                          |
| ----------------- | ------------------------------------------------------------------------------------------------ |
| `none` or omitted | No prompt caching is assumed.                                                                    |
| `automatic`       | The route caches matching prefixes without request markers.                                      |
| `explicit`        | The route caches up to breakpoints in the request. Accepted only for the IDs in the table below. |

For a new model on OpenRouter, registration sets `explicit` for the
supported IDs below when the model uses Chat or defaults to Responses.
For other models that select `wire_api: responses`, you must set
`cache_mode: explicit` on a supported ID to request breakpoints.

A Run checks the selected model before sending a breakpoint. Set
`prompt_cache: off` on the Agent to stop sending breakpoints. The Run
keeps its Workspace cache salt and `session_id`. The provider can still
cache automatically. To opt out at the model level, set `cache_mode: none`.

| Model IDs                                  | What a request sends                                                                          |
| ------------------------------------------ | --------------------------------------------------------------------------------------------- |
| `anthropic/`                               | Breakpoints on `system` and the Stable Prefix.                                                |
| `openai/gpt-5.6`, `openai/gpt-6`           | Those, one on the previous step's position, and `prompt_cache_options: {"mode": "explicit"}`. |
| Anything else, such as Gemini and DeepSeek | No markers. These routes cache on their own, Gemini unevenly.                                 |

The Chat API uses `cache_control: {"type":"ephemeral"}`. The Responses API
uses `prompt_cache_breakpoint: {"mode":"explicit"}` on an `input_text`
part. OpenRouter ignores `cache_control` inside `input`. Both formats place
breakpoints at the same positions. The first text block starts with the
Workspace cache salt. For Chat this is `system`. For Responses it is the
first `developer` item.

Responses requests with breakpoints carry each tool result as one
`input_text` part. Moving a breakpoint preserves earlier results. Volatile
content and media carry no breakpoints. Message catch-up and media
deferral change the tool set before the prefix, so these steps omit
breakpoints. The fallback byte count includes breakpoint framing.
Provider input usage normally determines the next compaction check.

Each attempt records the decision in `evidence.prompt_cache`. The
`breakpoints` field indicates whether the request carried any. The
`resolution` field explains the decision.

| `resolution`         | When                                                                                                                                                                              |
| -------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `off`                | The Agent says `prompt_cache: off`, or the model says `cache_mode: none` for a listed ID.                                                                                         |
| `markers`            | The model accepts breakpoints. A catch-up or media-deferral step, a standalone summary and MCP sampling still go without them.                                                    |
| `provider_automatic` | The provider caches on its own: a Plan Connection, a model that declares `cache_mode: automatic`, or an OpenRouter ID that starts with `deepseek/`, `google/gemini` or `openai/`. |
| `unsupported`        | Anything else, such as a Keyless endpoint, or a Claude model that does not declare `cache_mode: explicit`.                                                                        |

On GPT-5.6 and later models, `cache_mode: none` requests explicit caching
without markers to suppress implicit writes. Omitting the setting allows
implicit writes.

### Chat Completions or Responses

A model that uses an OpenRouter Connection pins its `wire_api`. If a new
definition omits it, registration uses the defaults below. [Route
checks](../operations/evidence/2026-12-22-openrouter-responses-probes/README.md)
determined which families use `responses` under ADR 0251.

| Model IDs                                                     | Written `wire_api`                    |
| ------------------------------------------------------------- | ------------------------------------- |
| `anthropic/claude-`, `openai/gpt-5.6`, `openai/gpt-6`         | `responses`                           |
| `google/gemini-3`, `google/gemini-4`                          | `responses`                           |
| Those, with `audio` among the modalities                      | `chat`, except `openai/gpt-6.3-astra` |
| Those, with a `compression_opt_out` approval on a media route | `chat`                                |
| `anthropic/claude-sonnet-5.6`, `google/gemini-3.1-flash-lite` | `chat`                                |
| Anything else                                                 | `chat`                                |

Claude Sonnet 5.6 and Gemini 3.1 Flash Lite stay on `chat`. The recorded check
could not confirm cache separation over Responses.

The API stays fixed during a Run. A saved definition without `wire_api`
uses `chat`. Registration rejects `responses` when the model's media route
lists AAC or FLAC audio, which that API refuses.

### Staying on one provider

Each Run step sends a `session_id` so OpenRouter can reuse the same
provider's cache. The value begins with `aidash-session-` and ends with a
128-bit HMAC derived from the Workspace and Run IDs under the Cache Salt
Key. OpenRouter and its Broadcast destinations receive the opaque value.
The broker rejects other formats.

### Cache usage and cost

Changing the middle of a request invalidates the rest of its cached
prefix. Repeated steps can therefore incur fresh writes. Check input,
cache reads, and writes against the actual charge for the model route.
The [route check](../operations/evidence/2026-11-07-prompt-cache-routes/README.md)
and [explicit caching comparison](../operations/evidence/2026-10-10-prompt-cache-explicit/README.md)
record the tested models and observations.

## Operations

Configure the same Cache Salt Keys across the deployment. See
[Worker activation](../operations/worker-activation.md). Cache-hit metrics come
from the usage ledger (#177) and `aidash_model_tokens_total`. See
[HTTP observability](../operations/http-observability.md).
