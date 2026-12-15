---
status: accepted
---

# 0195. Space Base staging counts as a Runner observation

Decided on 2026-12-09 in the #1424 grilling. Amends [ADR 0181](0181-each-running-task-gets-its-own-execution-pod.md).

A Task Pod's provisioning lease lasts 30 s, and only the Runner's observations extended it. The server sends the Space Base to the Runner before it asks for the Pod, and during that transfer the Runner has nothing to observe: the Pod does not exist yet. A blob that could not be sent in 30 s never arrived. The lease lapsed, the server re-placed the Pod and sent the blob again from offset 0.

## Decisions

- **Accepted staging segments extend the lease.** When the Runner accepts a Space Base segment, the server extends the lease of every Task Pod of that Space that is still `provisioning` to now + 30 s, at most once per 10 s (`RENEW_INTERVAL`). A lease that has already lapsed is never revived, because the incarnation may already have ended. A dead Runner accepts nothing, so it keeps nothing alive.
- **Transfer is tus 1.0 core.** The route is `/v3/spaces/{space}/base/blobs/{digest}`. `HEAD` reports `Upload-Offset` and `Upload-Length`. `PATCH` carries up to 16 MiB of raw bytes as `application/offset+octet-stream` and answers `409` on an offset mismatch, after which the sender reads `HEAD` again. The length is unknown at first and is declared on the `PATCH` that reaches the end of the blob (`creation-defer-length`). The Runner checks the final SHA-256 and answers `460` for a mismatch, and the sender then restarts that blob from 0, which counts as no progress. The base64 JSON chunk route is removed.
- **A correct partial blob resumes.** The sender continues at the offset `HEAD` reports and reads the blob with a range.
- **Staging runs off the processing sweep.** One background job per (Runner, Tenant, Space, set of Space Base versions) is shared by every waiting operation. Operations stay `prepared` with the reason "Space Base staging", and the sweep only reads the job's state. The 600 s stale-placement clock does not run while staging.
- **One Runner folder per Space.** Blobs are content-addressed and shared by every version of the Space, so a new version sends only its new blobs.
- **No Pod fence on the route.** The Runner credential and the Tenant-Space binding authorize it. A blob is digest-checked, and the fence protects Task Layer writes, which this route does not make.
- **Stall rule.** A job that has had no accepted bytes for three consecutive 30 s windows is stalled. The command then fails unsent with `SPACE_BASE_STAGING_STALLED` ("The Space Base could not reach the Runner, so the command did not run. Submit it again."), and a resubmitted command starts a fresh job. There is no total time cap while bytes keep arriving.

## Considered options

- **Extend the lease on the server without a Runner acknowledgement.** A dead Runner would keep its placement alive for as long as the server kept sending. Counting only accepted segments ties the extension to the Runner's own answer.
- **Stage before placement, once per Space version.** It needs a staging step outside any Task, and a new Pod on a node that lacks the blobs would still wait. The job keyed by Space and versions gives the same single transfer without a new lifecycle.
- **Stage eagerly on every Fold.** It sends bytes for Spaces that may never start another Task.

## Consequences

- A large Space Base reaches the Runner over any number of leases as long as the Runner keeps accepting 16 MiB segments, so the floor is about 0.53 MiB/s.
- Other Pod operations and capability reconciliation no longer wait behind a transfer.
- The blob store has no size query and rejects a range past the end of a blob. The sender therefore keeps one reader open per attempt and declares `Upload-Length` on the `PATCH` that reaches the end of the blob, found by a short read or a one-byte read-ahead. An empty `PATCH` with the length ends a blob whose last segment was already accepted. A resumed attempt reads and skips the bytes the Runner already holds.
