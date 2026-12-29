# OpenRouter Responses against Chat, by model family (#2139, ADR 0251)

Checked on 2026-12-22 with `probe.py` and the ignored Broker test named below.
The question is the gate of ADR 0251: for which model families is
`wire_api: responses` as good as `wire_api: chat`, so that new definitions may
default to it.

## Result

| Family                        | Models called                             | Text and images  | Audio input                                                        | Default for new models                                                        |
| ----------------------------- | ----------------------------------------- | ---------------- | ------------------------------------------------------------------ | ----------------------------------------------------------------------------- |
| `anthropic/claude-`           | Haiku 4.5, Haiku 5.5, Sonnet 5.6          | At parity        | Not offered                                                        | `responses`, `cache_mode: explicit`; Sonnet 5.6: `chat`, `explicit`           |
| `openai/gpt-5.6`              | Luna                                      | At parity        | Not probed                                                         | `responses`, `explicit`; `chat` if audio is declared                          |
| `openai/gpt-6`                | GPT-6 Luna, 6.1 Terra, 6.2 Sol, 6.3 Astra | At parity        | GPT-6.3 Astra at parity; others not probed                         | `responses`, `explicit`; `chat` if audio is declared, except on GPT-6.3 Astra |
| `google/gemini-3`, `gemini-4` | 3.1 Flash Lite, 3.8 Flash, 4 Hydrogen     | At parity, noisy | **Not at parity**: Chat takes AAC and FLAC, Responses refuses them | `responses`; `chat` if audio is declared, and for 3.1 Flash Lite              |
| Any other family              | None                                      | Not probed       | Not probed                                                         | `chat`                                                                        |

**Two models are exceptions and default to `chat`:** Claude Sonnet 5.6 and
Gemini 3.1 Flash Lite. A family gets `responses` only for what this evidence
established, and their cache salt isolation was not (see that section). They may
move once a repeat of the `salt` group shows it.

In-history exposure (`additional_tools`, #1487) **failed** on this route.
`IN_HISTORY_EXPOSURE_ROUTES` stays empty.

## Conditions

`probe.py` sends the bodies Aidash's adapters send: salted instructions first,
append-only history, one volatile user message last, the same markers in the
same positions. All text is synthetic. Every call set `zdr: true` and
`require_parameters: true`. It made 1142 recorded calls for 3.12 credits, plus
about 0.1 credits of unrecorded trial calls while the script was written. The
Broker test cost about 0.9 credits more.

Numbers below are prompt tokens. "Read" and "write" are the cached tokens the
provider reported.

## Prompt cache and cost

Six steps of the same synthetic tool history over both APIs (four for Astra).
On every Claude and GPT model, each step read exactly what the previous step
had read plus written, on both APIs. The last step, as read / write:

| Model             | Chat       | Responses  | Cost of all steps, Chat / Responses |
| ----------------- | ---------- | ---------- | ----------------------------------- |
| GPT-5.6 Luna      | 6250 / 376 | 6227 / 380 | 0.00268 / 0.00267                   |
| GPT-6 Luna        | 6230 / 380 | 6255 / 377 | 0.00132 / 0.00132                   |
| GPT-6.1 Terra     | 6260 / 379 | 6256 / 379 | 0.01184 / 0.01183                   |
| GPT-6.2 Sol       | 6251 / 386 | 6331 / 377 | 0.02341 / 0.02333                   |
| GPT-6.3 Astra     | 5499 / 380 | 5491 / 379 | 0.07585 / 0.07536                   |
| Claude Haiku 4.5  | 5772 / 220 | 5779 / 211 | 0.01176 / 0.01175                   |
| Claude Haiku 5.5  | 8410 / 290 | 8387 / 289 | 0.00166 / 0.00166                   |
| Claude Sonnet 5.6 | 8358 / 293 | 8405 / 298 | 0.02922 / 0.02943                   |

The two APIs got separate conversations, so their sizes differ slightly.

Gemini takes no markers, charges no write and caches when it chooses. A step
from the third on "hits" when it reads anything:

| Model                 | Chat    | Responses |
| --------------------- | ------- | --------- |
| Gemini 3.8 Flash      | 13 / 18 | 16 / 18   |
| Gemini 4 Hydrogen     | 14 / 18 | 12 / 18   |
| Gemini 3.1 Flash Lite | 5 / 7   | 6 / 7     |

These samples are small. They show no difference between the APIs, not that
there is none.

## Instructions first (#1199)

Aidash sends the instructions as the first `developer` item, not in top-level
`instructions` (`lead_with_instructions`). Both placements over Responses, at
the fourth step:

| Model         | Top-level: read of prompt | First item: read of prompt | Cost of four steps |
| ------------- | ------------------------- | -------------------------- | ------------------ |
| GPT-6.2 Sol   | 2648 of 6171              | 5562 of 6147               | 0.0345 / 0.0190    |
| GPT-6.3 Astra | 2560 of 6070              | 5504 of 6090               | 0.1367 / 0.0758    |

From GPT-6.2 on, top-level instructions are therefore billed uncached on every
step, and the current placement avoids it. GPT-5.6, GPT-6, GPT-6.1, Claude
Haiku 5.5 and Gemini 3.8 Flash showed no difference.

## Cache salt isolation

A repeated body read its cache, and the same body under another salt line read
nothing, on GPT-6 Luna, GPT-6.1 Terra, GPT-6.2 Sol, GPT-6.3 Astra, GPT-5.6
Luna, Claude Haiku 4.5 and 5.5, Gemini 3.8 Flash and 4 Hydrogen. Not
established for Claude Sonnet 5.6, whose calls in this arm were refused (see
below), nor for Gemini 3.1 Flash Lite, where the repeated body read nothing.
New definitions of these two keep `chat`: `RESPONSES_FAMILIES` in
`crates/aidash-domain/src/model.rs` lists them before their families.

## Tool loop, streaming, reasoning and structured output

A streamed loop of four real tool calls and an answer, with reasoning items
replayed at every step:

- Every call had the right arguments, and on ten of the eleven models the right
  name. GPT-6 Luna sometimes called one of the seven unused tools instead of
  `read_file`: 13 of 48 calls over Chat and 3 of 48 over Responses. No replayed
  reasoning item was rejected. Cache reads grew as in the table above.
- Every Responses stream ended with `response.completed`, which carried usage
  and cost, and its text deltas matched the final text.
- The final answer missed a fact once on Haiku 4.5 over Responses, and once per
  API on Haiku 5.5 with random-token filler; that model was right on both APIs
  with plain prose.
- A strict JSON schema was followed on all 11 models over both APIs.

## Images and audio

PNG, JPEG, GIF and WebP in a user message were read correctly in all 88 calls
(11 models, two APIs).

**Media that a tool returned was measured in the wrong place.** Aidash sends it
to OpenRouter in a user message right after the tool result, on both APIs
(ADR 0208). The recorded `tool-media` calls put it inside the tool result, which
the Broker refuses, so they say nothing about a Run. `probe.py` now sends the
adapter's shape, but that group **has not been run again**. Until it is, the
evidence for tool media is the user-message rows here and in the table below,
and the tests that check the shape without a provider. The audio default of GPT-6.3
Astra rests on its user-message rows, which were measured in the right place.

For the record, the calls as they were made: a PNG inside the tool result was
read correctly by all 11 models over both APIs, and GPT-6.3 Astra heard WAV,
MP3, M4A, OGG and WebM there, three times out of three on each API. They set
`tool_choice: none`: in a first round without it, Astra and Gemini 4 Hydrogen
often opened the file again instead of answering, on both APIs. AAC and FLAC
were not sent there.

| Model                 | Chat                                                     | Responses                                         |
| --------------------- | -------------------------------------------------------- | ------------------------------------------------- |
| Gemini 3.8 Flash      | WAV, MP3, M4A, OGG, WebM, AAC, FLAC                      | WAV, MP3, M4A, OGG, WebM                          |
| Gemini 4 Hydrogen     | WAV, MP3, M4A, OGG, WebM, AAC, FLAC                      | WAV, MP3, M4A, OGG, WebM                          |
| GPT-6.3 Astra         | WAV, MP3, M4A, OGG, WebM; the provider refuses AAC, FLAC | WAV, MP3, M4A, OGG, WebM                          |
| Gemini 3.1 Flash Lite | All accepted, mostly heard wrong                         | All but AAC and FLAC accepted, mostly heard wrong |

OpenRouter's Responses API answers AAC and FLAC with HTTP 400 "Invalid
Responses API request" before any provider sees them. A model that declares
`wire_api: responses` with such a media route is now refused at registration.
`openai/gpt-audio-mini` has no zero-data-retention route and was not called.

## Usage records

Three OpenAI replies reported zero tokens and zero cost although they held 91
to 97 reasoning tokens: two over Chat (GPT-6.1 Terra) and one over Responses
(GPT-5.6 Luna). Sixteen repeats of one request, eight per API, all reported
usage. On a full cache hit Responses leaves `cache_write_tokens` out where Chat
reports 0; Aidash reads both as no write.

## Provider tools

An `openrouter:advisor` item was replayed over Responses and answered correctly
on eight models. GPT kept its cache.

Claude read **nothing** from its cache on the step after a request that carried
an OpenRouter server tool. The same happened over Chat with
`openrouter:datetime` (Haiku 5.5 and Sonnet 5.6, steps 2 and 3, both APIs). It
is a cost of these tools on Claude, not a difference between the APIs. It is
tracked in #2170.

## In-history exposure (#1487)

- The item Aidash encodes, `{"type":"additional_tools","tools":[...]}`, is
  refused with HTTP 400 on every model. OpenRouter requires a `role`.
- With `role: developer`, models called the appended tool correctly. A few
  runs, whose notice text the probe had invented, refused a head tool.
- GPT models read 0 tokens on the first step after the Entry and rewrote the
  head: 4075 written again on GPT-6.1 Terra. The next Entry left about 3,000 of
  4,300 tokens readable. Head tools in top-level `tools` helped the first Entry,
  not the second.
- Claude Haiku 5.5 and Sonnet 5.6 read through an Entry that carried no notice.
  Gemini read almost nothing.

One switch covers every family on this route, and GPT fails the cache
criterion, so the switch stays off.

## Broker and Data Protection

`enterprise/crates/aidash-broker/src/tests/cloud/live.rs` sends a tool loop
through Aidash's own adapter, the Capability Token issuer and the HTTP
Credential Broker to OpenRouter, over both APIs.

**The first run failed.** The Broker refused a replayed Responses `reasoning`
item with `capability_claim_violation`. Claude Haiku 5.5, Claude Sonnet 5.6,
Gemini 3.8 Flash and Gemini 4 Hydrogen stopped at the first step after a reply
with reasoning. Chat was not affected. The Broker now admits a `reasoning` item
that holds only the text, identifiers and opaque state OpenRouter defines for
it, and refuses any other key or media inside one.

After the fix:

| Model             | Loops per API | Steps that missed a warm cache, Chat / Responses |
| ----------------- | ------------- | ------------------------------------------------ |
| Claude Haiku 5.5  | 2             | 0 / 0                                            |
| Claude Sonnet 5.6 | 2             | 0 / 0                                            |
| GPT-6 Luna        | 6             | 0 / 0                                            |
| GPT-6.1 Terra     | 6             | 1 / 0                                            |
| Gemini 3.8 Flash  | 2             | Not counted: it caches when it chooses           |
| Gemini 4 Hydrogen | 2             | Not counted: it caches when it chooses           |

Every loop in the table gave the right answer, and every model replayed
reasoning over both APIs. In the one miss, OpenRouter moved the conversation
from OpenAI to Azure, which wrote the prefix again. An earlier run, which did
not record the provider, had two more misses of the same shape: GPT-6 Luna over
Chat and GPT-6.1 Terra over Responses. Their cause is not established. The test
stopped at a miss then; it now allows one per loop. A last run of all eight
cases on the final code passed.

A request with Zero Data Retention for Gemini 3.8 Flash, which has only Safety
Retention routes, was refused before any inference on both APIs. No log
line held the API key.

## Refusals by Claude Sonnet 5.6

Sonnet 5.6 refused prompts with random-token filler, and some with plain prose,
saying its classifiers had flagged cryptanalysis. It did so on both APIs and at
no cost. Its rows above come from the calls it accepted.

## Not covered

- Claude Opus and Fable, GPT-5.6 Sol and Terra, and Gemini models other than
  the three called. They take their family's default without a call of their
  own.
- The cache salt isolation of Claude Sonnet 5.6 and Gemini 3.1 Flash Lite. They
  default to `chat`.
- Audio on GPT-5.6 and GPT-6 models other than Astra. They stay on `chat` when
  they declare audio.
- Media that a tool returned, in the place where Aidash sends it: it was **not
  measured again** after `probe.py` was corrected, for any model. See "Images
  and audio".
- Routes without zero data retention.
- A Run through a deployed server and worker. The local end-to-end tests cover
  that path against a fake provider.

## Running it again

```bash
R=private/openrouter-responses; mkdir -p $R/audio $R/image
say -o $R/audio/s.aiff "The secret word is pineapple."
for f in wav mp3 m4a flac; do ffmpeg -i $R/audio/s.aiff -ar 24000 -ac 1 $R/audio/secret.$f; done
ffmpeg -i $R/audio/s.aiff -ar 24000 -ac 1 -f adts $R/audio/secret.aac
for f in ogg webm; do ffmpeg -i $R/audio/s.aiff -ar 24000 -ac 1 -c:a libopus $R/audio/secret.$f; done
for f in png jpeg gif webp; do ffmpeg -f lavfi -i color=blue:s=96x96 -frames:v 1 $R/image/blue.$f; done
python3 -I docs/operations/evidence/2026-12-22-openrouter-responses-probes/probe.py $R/cache.jsonl cache loop
(cd enterprise && cargo test -p aidash-broker --lib cloud::live -- --ignored --nocapture)
```

`OPENROUTER_API_KEY` must be set. A `probe.py` run starts no new call once the
costs it has read add up to 1 credit, or to `PROBE_CEILING`. It is a stop
threshold on that sum and not a limit on what OpenRouter bills. The real cost
can be higher in two ways: up to 20 calls run at a time, and those already sent
are billed on top; and a call whose reply is lost, by a timeout for example, or
arrives without `usage.cost`, counts as zero although it may be billed. Set a
credit limit on the API key for a hard stop. The output holds token counts, tool names and
verdicts, never prompts or the key.
