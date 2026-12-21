---
status: accepted
---

# Worker inference streams media from immutable handles under a process-wide memory budget

Decided on 2026-12-19 for [#1933](https://github.com/kent8192/aidash/issues/1933) (tracked in [#1957](https://github.com/kent8192/aidash/issues/1957)). This amends [ADR 0146](0146-a-limit-names-what-it-protects-counts-at-its-scope-and-says-so-when-hit.md) (replacing per-step `MEDIA_MEMORY_BYTES` once Layer 1 lands) and builds on [ADR 0153](0153-visibility-is-checked-per-transaction-and-a-step-waits-for-its-connections-before-it-starts.md) and [ADR 0227](0227-provider-responses-are-the-only-context-and-output-limits.md).

## Context

Workers run in 1 GiB pods with up to 64 concurrent slots (`deploy/helm/aidash/values.yaml`) and a 64 MiB `/tmp` `emptyDir`, yet media-bearing steps currently load full media bytes multiple times:

1. Tool execution runs `ModelInput` and `PageImage` sequentially (`concurrency.rs`) and re-resolves every previously selected media item on each new selection (`1 + 2 + … + N` loads in a turn, e.g. 210 loads for 20 page images).
2. At inference, media bytes sit simultaneously in `ModelRequest` (`Vec<u8>` or full base64 `String`), in the constructed `serde_json::Value` request DOM, and in `reqwest`'s serialized `Vec<u8>` body — roughly 3.7–4× raw media size — and `body: Value` stays alive through retries and response streaming.
3. Non-media paths also clone full contexts for `serde_json::to_value` digests, OpenRouter Responses adaptation, Goal judging per candidate, `goal_transcript` retention across waits, and Closing Extraction (up to 16 MiB per slot in RAM).
4. `MEDIA_MEMORY_BYTES` (256 MiB) is enforced per step rather than per worker process, which both blocks future video, high-resolution images and long audio and fails to protect a 64-slot 1 GiB pod from concurrent OOM.

## Decision

1. **Carry reopenable media handles, never raw media bytes, in `ModelRequest` (Layer 1).**
   - `ModelRequest` holds lightweight, reopenable handles naming storage identity, verified `sha256`, byte length, MIME type, rendition and history anchor.
   - Remove quadratic re-resolution during tool selection: each media selection checks only the newly selected item's header signature (first 12 bytes) and metadata.
   - At HTTP dispatch, stream the JSON request directly from typed structures (`reqwest::Body::wrap_stream`), reading media in fixed small chunks through a stateful incremental base64 encoder (preserving 3-byte alignment across arbitrary chunk sizes such as 64 KiB). Compute exact `Content-Length` from the same serializer rules (`4 * ceil(size_bytes / 3)` plus UTF-8 text, JSON escaping, `data:` prefix, transport framing, salt, tools and fixed rendition length, with overflow and short-read checks) so proxies that reject chunked uploads remain supported without buffering.
   - Drop request-side buffers before awaiting the response stream. Retries (such as ChatGPT Plan 401 token refresh) reopen handles from immutable inputs after rechecking authority. Separate upload progress/stall timeouts from response-header, SSE stall and total request deadlines.
2. **Preserve pre-egress integrity and authority per storage source.**
   - Direct one-pass streaming is permitted only for storage backends whose immutable object version, Tenant scope, byte length and verified `sha256` are guaranteed intact on read (note that `BlobStore::put` currently short-circuits `AlreadyPresent` on size match, so backend immutability/verification invariants must be explicitly satisfied).
   - Mutable sources (Scratch Space files), backends without read-time integrity guarantees, legacy DB-inline Thread Attachments (which coexist with `BlobStore`-backed attachments in `workspaces/repositories/media.rs`), and transcoded audio renditions copy to a disk-backed spool and verify `sha256` and exact length before streaming begins, so corrupted or modified bytes never leave the node.
   - Handle possession never grants future read authority: recheck current execution authority on initial send, 401 retry, history replay and worker restart.
3. **Eliminate non-media heap duplication and RAM-only Closing Extraction capture.**
   - Compute request digests (`cache_identity`, `inference_digest`, `source_request_digest`, `model_call` and replay keys) through streaming `Sha256` writers without materializing `serde_json::Value` trees, preserving each digest's existing canonical key ordering, field omission and versioning (noting that `content_parts` and `media_anchors` are already skipped in standard serialization; bump digest version explicitly if canonical bytes change).
   - Remove full request clones in OpenRouter Responses, per-candidate transcript cloning in Goal judging, and `goal_transcript` cloning held across inference waits.
   - For Closing Extraction (ADR 0126), treat local pod disk spooling strictly as an in-flight capture area (zero RAM retention; deleted on completion, abort or crash). Persistent cross-worker reuse continues to obey accepted-attempt commit, Tenant/attempt ownership, 15-minute expiry and ADR 0126 Context Journal fallback when a spool is absent or on another pod; spool exhaustion never fails ordinary inference.
   - Spool audio or media transcoding to disk-backed storage (never Kubernetes memory-backed `emptyDir`) and avoid uncompressed PCM WAV conversion whenever the authorized route accepts the source compressed format.
4. **Replace `MEDIA_MEMORY_BYTES` with a process-wide working-memory and disk-spool budget.**
   - Keep `MEDIA_MEMORY_BYTES` only until Layer 1 (#1957) lands, then retire it: under streaming, media file size no longer equals worker heap usage.
   - Bound total non-streaming working memory across all worker slots (context decoding, tool results, streaming buffers, SSE assembly, auxiliary calls and worker background jobs) with a process-wide budget integrated into Step Admission (ADR 0153), paired with a dedicated disk-backed spool volume and Kubernetes `ephemeral-storage` requests/limits (replacing reliance on the 64 MiB `/tmp` `emptyDir`).
   - Prevent deadlocks: acquire an initial permit sufficient for safe metadata loading before holding database connections or execution authority; **never** wait for additional memory or disk permits while holding DB connections or authority locks (release held resources and re-admit instead); fail fast when a single operation exceeds the process-wide ceiling; prevent double-permitting by auxiliary calls, Tenant starvation, and leaked permits on cancellation, timeout, panic or lease loss; expose wait reasons, usage and limits (ADR 0146).
   - Acknowledge that `worker.slots = 64` is an upper bound narrowed by admission. Set concrete numeric budgets from live pod cgroup/RSS/spool measurements (treating ~128 KiB per active media stream as a target hypothesis to verify empirically).
5. **Defer provider Files API and Broker streaming to Layer 2 behind the same handle boundary.**
   - Provider Files API streaming uploads ([#1958](https://github.com/kent8192/aidash/issues/1958)) require separate ZDR, retention, deletion, Tenant/Credential isolation and orphan-cleanup design (for example, OpenAI `/v1/files` sits outside ZDR).
   - Lifting the 16 MiB buffered inference body limit in `enterprise/crates/aidash-broker` ([#1959](https://github.com/kent8192/aidash/issues/1959)) requires both Rust and infrastructure design because the Broker currently deploys on Cloud Run (1 GiB RAM, in-memory writable filesystem, 32 MiB HTTP/1 request limit, no `h2c`) and must complete full policy validation before forwarding any byte upstream.

## Considered Options

- **Raise `MEDIA_MEMORY_BYTES` or worker pod memory limits without streaming.** Rejected: 4× in-memory buffering scales linearly with media size and slot concurrency, making video and long audio unviable on 1 GiB workers.
- **Unconditionally skip SHA-256 verification on every read.** Rejected: weakens existing pre-egress integrity checks where storage backends cannot guarantee immutable read integrity or where mutable/inline sources exist.
- **Keep Closing Extraction capture in pod-local memory.** Rejected: 16 MiB × 64 slots can exhaust a 1 GiB pod; disk-backed in-flight capture plus Journal fallback preserves cache reuse without RAM bloat or cross-pod fragility.
- **Design provider Files APIs and Broker Cloud Run streaming in the same ADR.** Rejected: Files APIs add external storage disclosure/retention boundaries, and Broker requires Cloud Run HTTP/2 (`h2c`) and storage/protocol architecture; both are tracked independently in #1958 and #1959.

## Consequences

- Worker heap usage for media transmission decouples from media file size (target hypothesis: $O(1)$ per active upload, to be verified on live 64-slot 1 GiB pods), unblocking video, high-resolution images and long audio.
- Enterprise Broker's 16 MiB inference body cap remains an explicit Broker-side limit (surfaced via ADR 0227's normalized rejection class) until #1959 lands.
- Helm charts must provision a dedicated disk-backed worker spool volume with explicit `ephemeral-storage` requests and limits rather than memory-backed `emptyDir`. The server gets its own private spool on the same terms, because admitting a Run message renders a WAV rendition of uncached compressed audio there.
