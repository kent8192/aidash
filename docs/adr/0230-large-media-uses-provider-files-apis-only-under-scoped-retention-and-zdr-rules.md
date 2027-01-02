---
status: proposed
---

# Large media uses provider Files APIs only under scoped retention and ZDR rules

Proposed on 2026-12-19 for [#1958](https://github.com/kent8192/aidash/issues/1958)
and its [M4 review](https://github.com/kent8192/aidash/issues/1958#issuecomment-7863856235).
This specifies Layer 2 of [ADR 0246](0246-worker-inference-streams-media-under-a-process-wide-memory-budget.md).

## Decision

A video or long audio clip can exceed the inline request limit even when the
worker streams every byte. Uploading it once lets later turns refer to the
same file, but gives a provider a copy that can outlive the Run. Treat that
copy as a revocable resource of one Run. Keep the immutable `MediaHandle`
as the source of truth. **No current Aidash route may stage a file.**

Resolve only items retained in the projection. Reuse a valid file on replay.
Otherwise prefer inline. Stage only when the exact encoded request exceeds
a documented transport limit or the provider explicitly rejects its size.
Use the same approved route. Never change provider, model, grant or
protection level to make the item fit. A file still consumes model context.
Keep [ADR 0245](0245-provider-responses-are-the-only-context-and-output-limits.md)'s
recovery budget and distinction between payload, Broker and context errors.
Neither a token estimate nor an upload failure proves Context Overflow.

## Two checks before any disclosure

[ADR 0137](0137-the-data-protection-level-is-what-aidash-asks-of-openrouter.md)
replaced [ADR 0104](0104-a-data-protection-level-is-met-by-what-aidash-requests-and-destinations-publish.md)'s
levels and destinations. Today the level governs OpenRouter inference.
Plan Connections and Tenant Keyless endpoints have independent prohibitions.
This decision adds a **separate storage check** using the effective level
for every staging destination. Passing inference policy alone never grants
storage. Inline-only still requires permission for that call and modality.

| Effective level                  | OpenRouter inference under ADR 0137                                                                | New storage check                                                                              |
| -------------------------------- | -------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| No Restriction                   | No data policy fields                                                                              | May stage with explicit approval and all safeguards below                                      |
| No Training (new Tenant default) | [`provider.data_collection: "deny"`](https://openrouter.ai/docs/guides/routing/provider-selection) | Inline only. Preserve the restriction on collection even where a provider promises no training |
| Safety Retention                 | `provider.zdr: true` and admitted `provider.only`                                                  | Inline only. Replay storage serves no abuse-prevention purpose                                 |
| Zero Data Retention (ZDR)        | As above, excluding Safety Retention                                                               | Inline only. Refuse any path requiring storage, even briefly or with scheduled deletion        |

Recompute [`DataProtection::combine`](../../crates/aidash-domain/src/data_protection.rs)
over the delegation chain and Deployment floor. A Tenant on another
Deployment counts as strictest. Honor both forbid switches and any stricter
provider account restrictions. Missing policy or capability evidence closes
the affected path. On OpenRouter keep `verified_routes` and
`provider_preferences` on both wires. Intersect current whole-request media
approval with the live model and endpoint capabilities and, where required,
`/endpoints/zdr`. Fail closed on catalog failure. Strict ZDR excludes
ambiguous safety flags and parent tags admitting a retained descendant.

### Provider capabilities checked on 2026-12-19

The [Provider Catalog](../../crates/aidash-domain/src/provider_credentials.rs)
and [inference factory](../../crates/aidash-integrations/src/inference.rs)
have no direct OpenAI Platform or Gemini Developer API grant. Either needs
its own Catalog decision under [ADR 0006](0006-provider-credentials-obtained-only-through-oauth.md),
fixed origins, account verification and an inference adapter. An upstream
model name on OpenRouter grants no access to its vendor's Files API.

| Route                                | File and inference contract                                                                                                                                                                                                                                                                                                                                                          | Aidash decision                                                                                                                                                                                                                      |
| ------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| OpenAI Platform                      | [`/v1/files`](https://developers.openai.com/api/docs/guides/your-data) is outside ZDR. [Uploads](https://developers.openai.com/api/reference/resources/files/methods/create/) of user data persist until deletion unless `expires_after` is set. [Responses file inputs](https://developers.openai.com/api/docs/guides/file-inputs) support document IDs with separate input limits. | Disabled. No verified video or audio file path. Inference `store: false` cannot change file retention.                                                                                                                               |
| Google Gemini Developer API          | [Files](https://ai.google.dev/gemini-api/docs/files) supports audio and [video](https://ai.google.dev/gemini-api/docs/video-understanding), up to 2 GB per file, 20 GB per project, automatic deletion after 48 hours and explicit deletion. [At-rest storage is independent of ZDR logging](https://ai.google.dev/gemini-api/docs/zdr), including on paid plans.                    | First candidate at No Restriction only. Require the full lifecycle below. No inferred exception from Vertex AI terms or a Google route on OpenRouter.                                                                                |
| ChatGPT Plan, Codex Responses        | [ADR 0007](0007-plan-connections-belong-to-one-subject.md) limits the subject's Plan Connection to Responses. The [adapter](../../crates/aidash-integrations/src/inference/responses.rs) accepts text and inline images and rejects audio.                                                                                                                                           | No video, file IDs or fetch URLs. Never send Plan Tokens to Platform Files, including after refresh.                                                                                                                                 |
| OpenRouter Chat and Responses        | [Video](https://openrouter.ai/docs/guides/overview/multimodal/videos) accepts data URLs or provider-specific remote URLs. [Responses audio](https://openrouter.ai/docs/guides/overview/multimodal/audio) accepts base64 or data URLs, excluding HTTP(S). [Stored files](https://openrouter.ai/privacy/) persist until deletion or account closure.                                   | Aidash Chat supports approved inline audio. Aidash Responses rejects audio. Neither adapter encodes video. PDF inputs and workspace file IDs establish no reusable audio or video file contract. Disable staging and external fetch. |
| Keyless, including Deployment-hosted | OpenAI-compatible Chat has no authenticated file namespace or standard retention contract.                                                                                                                                                                                                                                                                                           | Only supported inline parts. Private-origin permission and the hosted exemption confer no file access.                                                                                                                               |

Revalidate the exact model, wire, MIME type, size, duration, region, account
terms and cleanup operations before enabling a route and on capability changes.
Require each Tenant in the chain to opt in to that destination after
disclosure of its lifetime and deletion limits. Record approval revisions.
Pin a single endpoint for file use and disable upstream fallbacks.

## From a handle to a request

1. **Plan in `aidash-domain`.** Represent video explicitly alongside audio
   and image in selection, `MediaReference` and route validation. Decode old
   [references](../../crates/aidash-domain/src/media.rs) with their existing
   `audio` meaning. Select inline, provider file, omission or deferral per
   anchored handle. Keep remote IDs and URLs out of `ModelRequest`, the
   Context Journal, canonical digests, Closing Extraction captures and logs.
2. **Authorize in `aidash-application`.** Before lookup, upload, resume,
   retry, initial inference and **every replay**, including after restart,
   recheck the Run lease, current execution authority, source and transitive
   Read dependencies, `model.infer`, both policy checks, grant and retention.
   Use live [`ProviderAccess`](../../crates/aidash-application/src/provider_access.rs)
   and source authority, even on a cache hit. Repeat after processing waits
   and immediately before dispatch. Stop on cancellation or lease loss.
   Never infer permission from a handle, remote ID or stale approval.
3. **Stream in `aidash-integrations`.** The application upload port takes an
   authorized, reopenable `MediaHandle` and a fenced intent. Start, stream
   and finalize return session progress or an opaque reference. Inspect
   distinguishes processing, ready, missing, failed and unknown. Only the
   wire encoder resolves Ready into a media part. Stream directly from
   `BlobStore` only with immutable, verified reads. Otherwise verify length
   and SHA-256 in ADR 0246's disk spool before egress, including DB-inline
   and transcoded inputs. Use bounded chunks, exact lengths and verified
   offsets. Abort on short reads. Separate upload stall and processing
   deadlines and release buffers before waiting.
4. **Coordinate in `aidash-harness`.** Acquire process memory and disk
   permits through Step Admission before connections or authority locks.
   Release and re-admit on escalation. Fence side effects by lease and
   generation, observe interruptions during I/O and recheck authority on
   adoption. Keep ledger transactions short and outside network waits.

The Credential Broker has no Files operation. Keep brokered staging disabled
until it independently validates distinct, short-lived operation grants
bound to the intent, scope, method, target, size, digest and policy, including
the references in inference. Existing Chat, Responses and Discovery grants
cannot authorize uploads or deletes. Never bypass the Broker or forward
unvalidated content. [#1959](https://github.com/kent8192/aidash/issues/1959)
owns its 16 MiB body limit.

## Durable ownership and recovery

Persist one intent per upload generation in `server` through Reinhardt.
Enforce Tenant isolation on every lookup and a unique live owner per key.
Condition transitions on generation, owner lease and prior state. Concurrent
callers join the owner's result and independently reauthorize. Expired
owners cannot overwrite a successor or undo a deletion request.

### Reuse key

- Deployment, Node, Tenant and Run
- grant kind, pinned Provider Credential ID and key version (or Plan
  Connection ID, owner and generation if ever supported)
- verified provider account and project, origin, region, model and version,
  wire API and exact route tag
- source owner, object identity, immutable version and SHA-256, plus
  rendition, range, MIME type, exact length and SHA-256 of the bytes sent

Never share IDs across Tenants, Credentials or Runs, even for identical
bytes or the same provider account. A binding name or key fingerprint
cannot identify an account. Reject an unknown component. Track each
`MediaKey` separately so a fresh read gets its own history position.

### Retention deadline

Use the [ADR 0045](0045-document-snapshot-contents-follow-the-run-with-an-absolute-cap.md)
pattern of current Retention Rules and the immediate withdrawal of copies
from [ADR 0046](deprecated/0046-evidence-revocation-removes-stored-copies-but-not-the-context-journal.md).
[ADR 0138](0138-research-is-no-longer-a-category-and-page-reading-is-an-ordinary-tool.md)
retired Research revocation and its snapshot tables. Add a finite maximum
file age in seconds at Deployment and Tenant scope. An absent or zero limit
disables staging. Use the earliest of source retention expiry, provider
expiry and file creation plus the shortest approved age. Refuse upload
unless the provider guarantees expiry within that allowance. For example,
a 24-hour cap rules out Gemini even with prompt deletion scheduled. Apply
shorter rules immediately to existing copies. Replay never extends the
deadline. There is no post-Run grace period.

### State transitions

1. **Pending.** Before any upload I/O, commit the key, generation, lease
   fence, policy and approval revisions, timestamps, deadline, cleanup
   authority reference and a random, never reused provider lookup key.
   Require create-once semantics and authoritative lookup by that key
   even if the entire response is lost. Reserve an exclusive namespace
   and verify ownership before adoption or deletion. Quarantine collisions
   for investigation. Disable adapters lacking these guarantees.
2. **Uploading → Processing → Ready.** Save the protected resumable session
   before sending bytes. Persist the remote ID and expiry on finalization.
   Publish Ready only after exact identity, integrity, readiness, lifetime
   and authority checks in the same generation. A stale completion can
   only supply cleanup metadata. Encrypt locators at rest and redact them
   from errors and telemetry. Store no media or reusable credentials here.
3. **Delete pending.** Lease loss before Ready, processing failure, interrupted
   upload or uncertain creation fences the generation against reuse. A durable
   reconciler scans expired leases and unfinished intents independently
   of Run scheduling. Abort outstanding sessions where supported, find the
   exact object by the precommitted key and delete it. Never retry an
   ambiguous create blindly or identify orphans by filename or digest.
   An early 404 is inconclusive. Require a bounded window for late writes
   and visibility, and reconcile through it. Block replacement until the
   outcome is known.

For Gemini, reserve a random `files/<id>` as the immutable
[`File.name`](https://ai.google.dev/api/files) before starting the resumable
upload. Require the provider to honor that name and reject collisions.
Poll by name through `PROCESSING`. Require `ACTIVE`, matching `sizeBytes`,
`mimeType`, decoded `sha256Hash` and valid `expirationTime`. Send the returned
file URI and MIME type in the typed audio or video part on that same project
with conversation storage disabled. A display name is insufficient. Prove
these properties against the service before admitting the adapter.

### Revocation and deletion

Move **every** affected generation, including Pending, to Delete pending
on Run completion, failure or cancellation, source deletion, revocation or
loss of access, retention expiry, grant rotation or revocation, account or
route change, any applicable Data Protection Policy change (including a
tighter floor), or [Tenant Deletion](0060-tenant-deletion-cancels-work-and-revokes-only-outward-grants.md).
Invalidate at the initiating commit and durably enqueue cleanup there.
For remote changes use the source authority's revision and durable events.
Sweep current revisions and deadlines even without an event or another turn.
Stop active transfers, reject late publication and revoke fetch rights.
Restore never revives a file.

Before upload, provision a separate cleanup port restricted to inspecting,
aborting and deleting the intent's object and session. Its authority must
survive rotation and Tenant purge without retaining a revoked key or granting
content reads. If unavailable, refuse staging. Keep an encrypted cleanup
record outside cascade deletion, accessible only to the reconciler. Preserve
ADR 0060's refusal of ordinary credentials. Never substitute another grant.

Issue an idempotent delete immediately. Persist attempts, sanitized error
class and next attempt. Expose pending count and oldest age. Retry transient
errors with exponential backoff and jitter, capped at one hour between
attempts and eight attempts per cycle. Alert on exhaustion, lost cleanup
authority or missed deadlines. Keep unresolved records visible, retry daily
and on repair. Never treat a timeout, access denial or elapsed lifetime as
deletion. Mark **Deleted** only on confirmed removal or authoritative
absence in the original namespace after writes have settled. Erase locators
and cleanup grants then. Retain only a content-free audit outcome under
audit retention. Provider deletion cannot recall prior disclosures.

## Replay and evidence

[ADR 0208](0208-images-the-model-was-shown-stay-in-the-runs-history.md)
keeps the reference at the original tool result or Run Message. For each
eligible anchor, recheck the full key, policy revisions, Ready state and
expiry. Invalidate a missing or expired ID, including one rejected during
inference. After fresh authorization, re-upload the same immutable version
at most once per item per request. Repeat inference for a missing file only
after a definite pre-execution rejection within the retry budget. Unknown
outcomes follow ordinary inference recovery. Never re-upload past source
retention expiry or substitute a changed version.

If neither authorized representation works, record **Media Omission** with
the reason in place for optional Agent media. Preserve ADR 0245's ordered
prefix, reread guard and permanent omission through pending reconstruction.
Human-sent media retain Deferred Media and delivery guarantees. A forbidden
Run or route still stops, and unavailable authority waits for confirmation.

**Uploading, processing and fetching never establish Media Delivery.**
Have the encoder report exactly which anchors reached the final request,
including the mapping from each ready reference to its source. Use that
manifest at [response adoption](../../crates/aidash-harness/src/agent.rs)
so a selection replaced during recovery earns no credit.
Commit those anchors, source versions, rendition digests, route, Run and
Inference Attempt with the Accepted Response under the Run save fence.
Discarded, incomplete, refused or rejected attempts earn no credit.
Preserve reported usage independently. Withhold strict
[ADR 0211](deprecated/0211-evidence-for-a-work-queue-item.md) evidence if the route can
silently drop media. Keep past deliveries through omission, cleanup and
replay eviction, protect unfinished Item evidence and recheck reader access
at judgment. Audio or video cannot satisfy a Page Image requirement.

## URL transfers

External fetch is disabled by default. A future route must pass the same
storage and authorization checks and authenticate the fetching provider.
Serve only one immutable rendition by HTTPS GET from an Aidash gateway.
Bind an opaque one-use grant to its scope, attempt and audience. Expire it
at the earliest of 60 seconds, attempt end, authority expiry and retention
deadline. Recheck live authority at redemption and interrupt the stream
on revocation or expiry. A retry, range or re-fetch requires a fresh bounded
grant. Never expose a public bucket, reusable signed URL, caller-selected
target or redirect.

Apply egress and SSRF checks to every outbound hop, including returned
upload session URLs. Pin approved HTTPS origins and paths, validate DNS and
the connected address, reject private, local and metadata destinations,
disable redirects and never forward credentials across origins. Keep URLs
out of history, logs and referrers.

## Minimum acceptance scenarios

Exercise the normal Run and Work Queue paths. Inspect actual provider
requests, durable state and visible history. Deploy the ledger, cleanup
worker and any required Broker checks before enabling writers. On rollback
disable new uploads and keep cleanup running.

| Exercise                                                                                        | Required observation                                                                                                                                     |
| ----------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Stream an oversized video and long audio, then replay on another worker                         | One bounded upload per handle, verified offsets and digest, no use before Ready, same anchored part on both turns. Corrupt spool input sends zero bytes. |
| Vary one key component at a time for identical bytes, race two owners                           | No cross-scope reuse or deletion. One live upload per key.                                                                                               |
| Exercise all levels, stricter chain and floor, missing catalog, Plan, Keyless and legacy Broker | No forbidden upload, URL or fallback. Reject a storage grant used for inference and vice versa.                                                          |
| Kill the worker after finalization before saving the ID, delay visibility and fail deletion     | A replacement finds the orphan by intent, survives early absence, alerts on exhaustion and confirms deletion after repair.                               |
| Trigger each invalidation during upload and between turns, including purge and restore          | No stale send, publication or revival. Cleanup proceeds without Run authority.                                                                           |
| Expire a file before replay, then revoke the source                                             | One authorized replacement, then omission or human deferral without resurrection.                                                                        |
| Upload successfully, reject or truncate inference, then accept and later omit                   | Only the accepted inclusion earns evidence. The original delivery survives deletion and remains access-controlled.                                       |
| Replay a URL, change object or audience, expire or revoke it, redirect or rebind DNS            | Deny the fetch before bytes leave.                                                                                                                       |
