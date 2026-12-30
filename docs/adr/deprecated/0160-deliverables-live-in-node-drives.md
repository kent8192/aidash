---
status: deprecated
---

# Deliverables live in Node Drives

Decided on 2026-11-26 in the [#1019](https://github.com/kent8192/aidash/issues/1019) grilling. The Drive contract is in [#1020](https://github.com/kent8192/aidash/issues/1020), and the Artifact and Working Area removals are in [#1023](https://github.com/kent8192/aidash/issues/1023).

## Context

The Artifact table duplicates the final answer a Task already posts to its Thread. Files the Task wants to keep live in a Working Area tied to one person, Agent and Thread. A Node needs its own durable collection for work it shares with other departments.

## Decision

Every Node owns one Drive. People in the Tenant can read an open Drive. Closing a Drive restricts reads to people who can give work to the Node and its administrators. A person's private folder is visible to that person and Node administrators. The same checks apply to file previews, historical versions, and search results. People who can give work to the Node can publish and trash files they may write. A Subnode publishes to its creating Node with its creator's requester authority.

A Task may publish at any point. It selects Scratch Space files, gives a destination prefix and supplies a base version for each path it writes or removes. A concurrent change to any of those paths refuses the whole publication and returns the conflicting paths. Uploads transfer in parts and reuse tenant-scoped SHA-256 blobs. A publication changes the affected manifest entries in one transaction. The version names its author and, for an Agent publication, the Task. A publication estimated to take longer than a minute resumes from its saved plan and reports progress.

Direct uploads reuse the Reference upload, chunk and commit flow. Repeating the start request returns the saved byte offset, and repeating a chunk is safe when the bytes match. The server verifies the complete digest before it publishes a Drive File. The backing storage determines available capacity.

Every file version has an interval of Drive versions in which it is visible. Trash retains a deleted file for 30 days. References from a Deliverable or Correction Request retain the versions they need. Departed members' private folders enter the trash. During the Node deletion grace period, an administrator may move the Drive to another Node. The move preserves its ID and version history. The receiving Node must have an empty Drive. A restore of the original Node leaves the moved Drive with its new owner.

Drive publication carries an explicit index selection. A person's upload checks indexing by default. Drive search uses the Tenant's active embedding setting. Indexing splits text into passages of roughly 2,000 characters with 200 characters of overlap and line ranges. The index can extract text from PDF and Office formats, embed supported images, and match path and name for other files. The Tenant can reuse embeddings for the same digest and model. A publication with estimated indexing spend over USD 10 waits for the requester to confirm. The files are readable while indexing waits. Trash entries are absent from search.

The Completion Message includes the Task's published Drive versions, any Scratch Space files attached when it ended, and Outside Versions. Other Nodes receive results as Completion Message attachments. The Reference set stays pinned to its Agent version. Drive and Scratch Space storage are measured per Node. Charging it against Budgets is tracked in [#1156](https://github.com/kent8192/aidash/issues/1156).

## Consequences

Node files can outlive a Thread and be found by meaning. The Drive's history stores changed paths and retains the immutable content needed by Deliverables. A Task may publish to the Node Drive without waiting for a Goal verdict. A reader must still have access to the Drive and folder when opening a historical result.

## Amendment (2026-12-02, #1241)

[ADR 0182](../0182-drive-publication-checks-what-was-read-and-merges-by-file-kind.md): publications that carry read dependencies are also checked for what they read, and conflicting paths are merged by file kind where possible.

## Amendment on 2026-12-16 for index publication and repeat charges

Pin each build to a set of input versions. Store completed work and
progress separately from searchable results. A single passage cannot
establish that a document is complete. Publish a complete build at once
and take later changes into the next build. Keep the previous index
available. Always check the file version, deletion and access before
returning a result. A changed file may be absent until the next build.

Keep paid computation outside the transaction that publishes the result.
After a lost response, look for a durable result or a safe way to replay
the request. If another charge is possible, require separate confirmation
for just the affected portion, even below the ordinary USD 10 threshold.
Keep the original estimate and Budget checks. Unknown spend stays unknown.
An earlier estimate, a duplicate click or a stale client cannot authorize
a new paid attempt.

While confirmation is pending, pause all new paid calls for that request.
For a Tenant switch, this covers both Drive and Thread work for the same
settings revision. Continuing to pay for other parts could waste money
if the requester later declines. Save replies already in flight. Free checks and
independent requests can continue. Release database connections and worker
slots while waiting. Before resuming, reconcile late replies and recheck
authority and Budgets. Consent covers one retry of the affected portion.

### A Drive publication

Only the requester can confirm a repeat charge. If the requester declines
or loses the required access, end that indexing request. If access cannot
be verified, keep it pending. Preserve the files, published index, saved
work and spending evidence under their usual access and retention rules.
A later request cannot bypass confirmation by using a new request ID.

### A Tenant Embedding Switch

Any administrator who currently has authority to switch the Tenant model
can confirm a repeat charge for a pending switch, even if someone else
started it. Check authority at confirmation and record the actor, settings
revision, affected inputs and attempt. The ordinary host command that
confirms a model change grants no consent to repeat a charge. This consent
is also separate from the
[Memory acknowledgement](../0126-every-agent-has-a-built-in-memory-on-its-own-model-admitted-without-a-person.md).

An explicit refusal cancels only the pending switch identified by that
settings revision. No answer leaves the switch pending. Show the affected
switch before asking for a decision. Verify the actor and revision again
when recording it. A late answer cannot affect a later switch to the same
model. Keep the active model and the records of calls already sent.
Neither cancellation nor a late reply can publish a cancelled build.

Use a short transaction to record who owns the build and when to retry it.
Release the job lock before rebuilding Thread indexes. Retain the required
source authority. Check the settings revision, active sources and all
required replacement indexes again before activating them together.
Keep searches on the current model until then. An unfinished personal
publication is outside the set of ready Drive publications. Reference
Documents keep the model pinned to the Agent version.

## Amendment on 2026-12-20 (#2075)

[ADR 0253](../0253-task-settlement-typed-failures-and-deliverable-lineage.md): Deliverables receive an immutable `DeliverableId` at generation time recorded in `Task Settlement` rather than owned by the Completion Message, while Drive versions, Fold targets, Thread Attachments, deliveries, and consumer verification attach as subsequent pinned bindings to that same identity. Correction Requests raise confirmed Deliverable Taint in affected Task Plans at Drive path granularity and support a dedicated entry point when targeting a Deliverable of an already-closed Root.
