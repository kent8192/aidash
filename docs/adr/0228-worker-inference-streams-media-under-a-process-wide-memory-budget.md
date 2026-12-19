---
status: accepted
---

# Worker inference streams media from immutable handles under a process-wide memory budget

Decided on 2026-12-19 for [#1933](https://github.com/kent8192/aidash/issues/1933). This amends [ADR 0146](0146-a-limit-names-what-it-protects-counts-at-its-scope-and-says-so-when-hit.md) (replacing per-step `MEDIA_MEMORY_BYTES`) and builds on [ADR 0153](0153-visibility-is-checked-per-transaction-and-a-step-waits-for-its-connections-before-it-starts.md) and [ADR 0227](0227-provider-responses-are-the-only-context-and-output-limits.md).

## Context

Workers run in 1 GiB pods with up to 64 concurrent slots (`deploy/helm/aidash/values.yaml`), yet media-bearing steps currently load full media bytes multiple times:

1. Tool execution re-resolves every previously selected media item on each new selection (`1 + 2 + … + N` loads in a turn, e.g. 210 loads for 20 page images).
2. At inference, media bytes sit simultaneously in `ModelRequest` (`Vec<u8>` or full base64 `String`), in the constructed `serde_json::Value` request DOM, and in `reqwest`'s serialized `Vec<u8>` body — roughly 3.7–4× raw media size — and `body: Value` stays alive through retries and response streaming.
3. Non-media paths also clone full contexts for digests (`serde_json::to_value`), Goal judging, OpenRouter Responses adaptation, and Closing Extraction (up to 16 MiB per slot in RAM).
4. `MEDIA_MEMORY_BYTES` (256 MiB) is enforced per step rather than per worker process, which both blocks future video, high-resolution images and long audio and fails to protect a 64-slot 1 GiB pod from concurrent OOM.

## Decision

1. **Carry reopenable media handles, never raw media bytes, in `ModelRequest` (Layer 1).**
   - `ModelRequest` holds lightweight, reopenable handles naming the immutable storage identity, verified `sha256`, byte length, MIME type, rendition and history anchor.
   - Remove quadratic re-resolution during tool selection: each media selection checks only the newly selected item's header signature (first 12 bytes) and metadata.
   - At HTTP dispatch, stream the JSON request directly from typed structures (`reqwest::Body::wrap_stream`), reading media from `BlobStore` in small fixed chunks (e.g. 64 KiB) through an incremental base64 encoder. Derive the exact `Content-Length` from the same serializer rules (`4 * ceil(size_bytes / 3)` plus framing, URL prefix, escaping and text) so proxies that reject chunked uploads remain supported without buffering.
   - Drop request-side buffers before awaiting the response stream. Retries (such as ChatGPT Plan 401 token refresh) reopen handles from immutable inputs. Separate upload progress/stall timeouts from response-header and SSE stall timeouts.
2. **Verify integrity before egress.**
   - Immutable `BlobStore` objects (Drive files, Thread Attachments, stored Page Images) stream directly in one pass under their stored verified digest.
   - Mutable sources (such as Scratch Space files) copy to a disk-backed spool and verify `sha256` before streaming begins, so corrupted or modified bytes are never sent externally. Handle possession never grants future read authority.
3. **Eliminate non-media heap duplication and RAM capture.**
   - Compute request digests (`cache_identity`, `inference_digest`, `source_request_digest` and replay keys) through streaming `Sha256` writers without building `serde_json::Value` trees, preserving each digest's existing semantics and versioning.
   - Remove full request clones in OpenRouter Responses, per-candidate transcript cloning in Goal judging, and `goal_transcript` cloning held across inference waits.
   - For Closing Extraction (ADR 0126), tee eligible text-only requests to a bounded disk-backed spool (zero RAM retention; deleted on completion, expiry or abort) instead of holding up to 16 MiB per slot in memory.
   - Spool audio or media transcoding to disk-backed storage (never Kubernetes memory-backed `emptyDir`, which counts against container memory) and avoid uncompressed PCM WAV conversion whenever the authorized route accepts the source compressed format.
4. **Replace `MEDIA_MEMORY_BYTES` with a process-wide working-memory budget.**
   - Retire the per-step `MEDIA_MEMORY_BYTES` (256 MiB) constant; under streaming, media file size no longer equals worker heap usage.
   - Bound total non-streaming working memory across all worker slots (context decoding, tool results, streaming buffers, SSE assembly, auxiliary calls) with a process-wide budget integrated into Step Admission (ADR 0153), paired with a disk-backed spool limit.
   - Acquire memory permits **before** holding database connections or execution authority so concurrent slots cannot deadlock waiting on each other; release on completion, cancellation or failure, prevent starvation across Tenants, and expose wait reasons, usage and limits (ADR 0146). Set concrete budget numbers from live pod measurements rather than guesses.
5. **Defer provider Files API and Broker streaming to Layer 2 behind the same handle boundary.**
   - Streaming uploads to provider Files APIs (for multi-hundred-MB video or long audio exceeding inline payload limits, which require separate ZDR, retention, deletion and Tenant-isolation guarantees) and removing the 16 MiB buffered inspection ceiling in `enterprise/crates/aidash-broker` (which must validate the full JSON policy before forwarding bytes upstream) are follow-up issues that build on the `MediaHandle` and transport boundary defined here.

## Considered Options

- **Raise `MEDIA_MEMORY_BYTES` or worker pod memory limits without streaming.** Rejected: 4× in-memory buffering scales linearly with media size and slot concurrency, making video and long audio unviable on 1 GiB workers.
- **Re-hash immutable `BlobStore` objects on every inference before streaming (2-pass read).** Rejected: doubles storage I/O for large videos without improving integrity over verified immutable storage; 2-pass verification via disk-backed spool is reserved for mutable sources such as Scratch Space.
- **Drop Closing Extraction capture completely and always rebuild from the Context Journal.** Rejected: teeing eligible text-only streams to a disk-backed spool eliminates RAM retention while preserving exact-prefix cache reuse.
- **Design provider Files APIs and Broker streaming inspection in the same ADR.** Rejected: Files APIs carry distinct data-protection and retention semantics (for example, OpenAI `/v1/files` sits outside ZDR), and Broker validation cannot forward unverified prefixes; both deserve dedicated design once Layer 1 removes worker heap bottlenecks.

## Consequences

- Worker heap usage for media transmission becomes $O(1)$ per active upload (~128 KiB buffer), unblocking video, high-resolution images and long audio on 1 GiB worker pods.
- Enterprise Broker's 16 MiB inference body cap remains an explicit Broker-side limit until Layer 2 replaces buffered JSON parsing with spooled or protocol-validated forwarding.
- Kubernetes deployments configuring worker spool volumes must mount disk-backed storage rather than memory-backed `emptyDir`.
