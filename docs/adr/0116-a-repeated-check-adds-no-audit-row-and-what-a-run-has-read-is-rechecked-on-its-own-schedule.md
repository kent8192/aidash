# A repeated check adds no audit row, and what a Run has read is rechecked on its own schedule

Amended by ADR 0221 (2026-12-15, #1733): the Read Recheck accepts only reads that reached the Run as a Run Input or that it wrote, and it walks producers along Run Inputs only, never along Thread membership.

Amended by ADR 0129 (2026-11-11): a Read Recheck that cannot reach a Node records the miss as unconfirmed, and a Live preview waits instead of serving.
Decided on 2026-11-07 for #758 and #752. One build of 11 Runs wrote 38 million Authorization Decisions, 15 GB and nearly the whole database, and platform time passed model time. Measured by which checks each commit contained, 56 % of the rows came from Egress, 24 % from the sweep over running commands, 19 % from worker boundaries, and 0.14 % from people alone. The cause was a getter: `run_for_interaction` walks everything a Run has read, and every Egress request and sweep pass called it. `decide` also always wrote, so checking and recording were one step.

We split the check in two. The Continuation Check runs on each Egress request and each pass over a running command, and asks only whether the Run may still run. The Read Recheck asks whether everything the Run read may still be read. It runs at each worker boundary and, for what runs between boundaries, every 30 seconds on a loop of its own. Inside one check nothing is looked up twice and rows are loaded together, so the statement count does not grow with the reads. Read Coalescing then records a repeated allow once per Run or Remote Grant, subject, action, resource and policy revision.

## Dashboard state preload

The bounded `/api/state` read preloads the raw rows needed for its Run and Workspace windows. Each scanned batch of up to 100 events preloads the Runs it names before checking those events. Registry data is also loaded in batches, while both Catalog and Marketplace checks still run. The existing visibility and provenance rules judge every disclosure; the preload does not cache their verdicts, and other Run readers do not use it.

The rows belong to one request and authority. An authority change or savepoint rollback drops the preload. A failed visibility walk drops its verdicts but retains preloaded rows under the same authority. A withdrawal committed during a state read may therefore take effect on the next read instead of partway through the current one. Nothing from the preload carries over to the next request.

## Task Plan reads ([#1671](https://github.com/kent8192/aidash/issues/1671))

Several Participants can depend on the same upstream Runs through different Threads. Fetching those Runs and their Read dependencies for each Participant can make a single plan too slow to read. The Dashboard and the Conductor use the same freshness rule. One Task Plan read lasts only while the host prepares the plan for one `GET /api/threads/{id}/topology` request or one attempt at `task_plan_read`.

### The first read must succeed

Either reader can be first. With all required sources available, each must return the correct authorized plan within its existing timeout on the first attempt, starting with an empty local cache and Redis disabled. A successful retry or a result warmed by the other reader cannot satisfy this requirement.

The Conductor calls `conductor::plan::view` directly. An HTTP response cache cannot help it. In the shared plan reader, batch the source lookups and reconstruct each Subnode Journal once per version for execution status, queue progress, Participant details and recovery information. Reuse that work within the first read. Each distinct source still costs work, and tool dispatch and result persistence happen outside the plan reader.

The Conductor's wait loop and the Dashboard's history view use separate readers. Measure those paths independently before attributing any improvement to this change.

### What one read may cache

A single read may share raw records across Subnodes when their contents are independent of the reader's authority. These include Run metadata, Binding snapshots, Task and Message records, Drive entries and the Drive's open or closed state. Keep each record tied to its source, including its Thread where applicable. The host checks each disclosure under the current subject chain, Thread and publication context. Neither local decisions nor answers from another Node can authorize a different reader or context.

Discard the per-read cache when the Tenant or reading subject changes, when the lock epoch changes (including a savepoint rollback) and when the read ends, even on failure. The Dashboard state preload remains separate. A plan revision alone cannot validate a previous response. Queue items can finish and access to a source can change while the plan keeps the same revision.

If access to a shared source is withdrawn after the host checks Participant A, the same response may still include both A and B. This can put information in the Conductor's input after the withdrawal commits. The next read must reflect the withdrawal, even in the same Run. Confirming a result and handing it to another Task each require fresh checks under [ADR 0177](deprecated/0177-tasks-choose-their-own-topologies-and-declare-dependencies.md) and [ADR 0189](0189-check-conducted-read-dependencies-before-handoff.md).

An upstream Run can read a private file after A's check and then produce a new result for B. The host may show that result only after checking the Read dependencies that cover it. Read the result and its dependencies together or refresh the dependencies before disclosure. The Task's status, outcome, reason and Completion Message ID must describe the same attempt.

### Reuse across reads

The API and workers can avoid rebuilding the same committed Subnode Journal state on successive reads. Use Reinhardt's `InMemoryCache` within a process. Deployments with Redis can share that work across processes through `HybridCache<InMemoryCache, RedisCache>`. Redis is optional. If the cache fails, rebuild from PostgreSQL.

Only a committed Journal state at a known version or an immutable Binding snapshot already admitted for a Run is eligible for reuse across reads. Verify that the Run still exists and belongs to the same Tenant, Node and Thread before reusing its Binding. Each read checks the current Read dependencies and permissions and builds its own response. Neither cache layer stores authorization decisions or completed responses.

### Validating a cached Journal

A process can retain an old value after another process updates Redis. At the start of each Task Plan read, fetch the last committed sequence for all relevant Subnodes in one batch from PostgreSQL. This sets the target for each Journal in that read. A TTL controls retention. Only the database establishes which version the reader needs.

Scope the key to the Deployment, Cell and placement generation, Tenant, Node, Card trace and Subnode. Include the history generation, cache format version and target sequence. Change the history generation or invalidate both layers before reusing identifiers after a database restore or history replacement.

1. Use an exact hit only if the stored identity, format and sequence match the target.
2. On a miss, an earlier state can save work if it belongs to the same uninterrupted history. For example, to advance from 100 to 105, fetch and apply events 101 through 105 in order. Check continuity and the final sequence before caching the result under 105. A late writer of version 100 cannot overwrite version 105.
3. If the cache is ahead, the history is uncertain or the delta has a gap, discard that candidate and reconstruct the target from PostgreSQL. If PostgreSQL cannot establish or reconstruct the target, fail the read. Never serve a stale or empty plan as a fallback.

Publish only committed state to either layer. Apply pending events only inside their transaction and discard that work on rollback. A subsequent read, including a retry, obtains new targets.

### When a Node does not answer

A confirmed refusal hides the affected Participant details without signaling an outage. If a Node does not answer a check on a Participant's Read dependency, those details remain unconfirmed. Neither reader may learn the identity of a hidden Node or the existence of a hidden Task. A timeout of the whole read fails the request or call.

**Dashboard.** Show the confirmed information. Apply the disclosure checks in [ADR 0133](0133-a-list-says-how-many-items-it-could-not-confirm-for-each-silent-node.md) before signaling an omission. A Task Plan is a single view, so use one warning at the top without Node names, Task identifiers or counts. For example, “Some information could not be confirmed. This plan may be incomplete.” Suppress even the warning if it would reveal protected information. When the warning is present and no entries can be shown, keep the warning in place of the empty plan message. Clear it on the next complete read.

While the view is incomplete, keep confirmed Tasks and Threads available to readers and let authorized users stop running work. Disable structural changes, dependency edits and submission of change proposals until the plan can be read in full. The controls must respect the same disclosure boundary as the warning. The host still checks authority and plan consistency on each operation.

**Conductor.** A partial plan can lead the Conductor to repeat work or miss a prerequisite. If a required check is unconfirmed, `task_plan_read` returns a retryable error to the host and sends no partial plan to the model. Each attempt starts a fresh read, including the PostgreSQL version checks.

For this call, the existing `ToolRetry` schedule supersedes the five-retry cutoff in [ADR 0117](0117-an-authority-reaches-the-other-nodes-of-its-deployment-and-a-read-it-cannot-confirm-is-not-a-refusal.md) and [ADR 0129](0129-a-run-waits-out-a-service-that-does-not-answer-and-goes-on-by-itself.md). Retry after 2, 4, 8, 16 and 32 seconds, then about every five minutes. The scheduler applies jitter and honors any longer retry delay requested by the service. Pause the Run if the next attempt would exceed 24 hours from the start of the outage. The timeout for each individual read stays unchanged.

### Verifying Task Plan reads

On both paths, withdraw access to a common source between two Participant checks and verify what the reader sees in that response and on the next read. Repeat with access withdrawn before the read begins. Change the subject or Thread to one that cannot read the source and verify that the earlier allow does not carry over.

Exercise a change of Tenant, a switch of publication context and a rollback to a savepoint. Deliver a result after its producer reads a restricted source and reopen a Task between checks. Verify that the reader sees no restricted result or mixed attempts. Check the different outcomes for a refusal, a silent Node and a timeout, including a reader who cannot discover the Node.

In the Dashboard, check partial results with and without confirmed entries. Verify the warning, the available controls and their recovery on a complete read. Compare what a reader can see when a protected Task is absent and when its source is unreachable. A confirmed entry is hidden as well when the Run that planned it read the protected result ([ADR 0221](0221-a-run-reads-only-its-run-inputs-and-the-recheck-follows-them.md)); the reader then sees fewer entries, without a warning or the name of the hidden Node or Task. For the Conductor, keep the Node silent past the fifth retry, advance the Journal and restore service. Verify that only the newly confirmed plan reaches the model. Also check the pause at the outage bound.

For each entry point, start independently with an empty process cache and Redis disabled, then repeat with an empty Redis cache. Verify the first response against the expected visible Tasks, Participant outcomes, Completion Message IDs and queue progress. Measure warm local reads and reads from a second process sharing Redis separately. Exercise both directions of reuse between the API and the worker. Verify the hit in the receiving process and recheck access under its own authority.

Advance a Journal without changing the plan revision. Compare exact hits and delta replay with a full replay at the same sequence. Exercise a missing event in the delta, a late write of an older version, a restored history with reused sequence numbers and a rolled-back append. Check that a Redis failure falls back to PostgreSQL and that a database failure cannot return cached progress.

Compare a small plan, one where many Participants reach the same upstream Runs and one with distinct sources. Record SQL statements, Journal reconstructions and elapsed time before and after for both entry points. Measure plan preparation separately and include dispatch and result persistence in the tool's end-to-end time. Fetches of shared records must not grow in proportion to the Participant count. Set regression ceilings for SQL statements from these measurements.

Apply the first-read requirement to a workload comparable to the reported nine plan entries and 215 Work Queue items. A timeout must remain distinguishable from a successful read of an empty plan. Choose any tighter latency target after measuring both paths.

## Considered Options

- **Remember a verdict between Read Rechecks, until something changes.** A shared change counter would have to cover Catalog Approvals, Peer Mappings and others that keep their own revisions, and one missed bump leaves a revocation without effect. Rejected: no outcome carries over between checks, only the fact that a row exists.
- **Compress rows by time, such as one row a day.** A discarded row cannot be restored, and people produced 0.14 % of the rows. Rejected: what a person opens is still written on every request.
- **Keep what is already recorded in process memory.** It costs no statement, but a restart writes everything again, several processes write duplicates, and the rule becomes approximate. Rejected: the check reads the table in the transaction it already holds, and a unique index settles a race. A repeat still needs no new connection and no audit lock.
- **Run the 30 second check inside the existing sweeps.** The operation sweep handles every Tenant one operation at a time, so a slow check would delay other Tenants' commands, and the Live preview sweep ticks only every 60 seconds with retention work. Rejected.
- **Stop what is running when a Node does not answer.** Stopping a command would make installs fail under load, where a check can miss its limit with no Node down. A command therefore goes on to its own limit, and a revocation can take effect that late. A Live preview can serve for up to 24 hours, so it stops after five misses in a row, about 2.5 minutes, as `node_unreachable` and not as a revocation. ADR 0129 replaces the five-miss stop for a Live preview: the server reports a Node that does not answer as unconfirmed (#906), and the preview withholds its responses in an Outage Wait until the check is confirmed or the wait reaches its bound.

## Consequences

- From a revocation to a stopped request takes up to 30 seconds, plus one pass of the loop, plus up to 5 seconds for a request in flight. Egress used to refuse on the next request.
- A withdrawn command's requests answer `Forbidden`, and not that the operation expired, so the gateway reports them truthfully.
- The command's row is marked withdrawn, as `cancelling`, before the Runner is asked to stop it, so a Runner that is down does not keep its Egress open. Once it is marked, the operation sweep goes on asking the Runner, and the loop leaves it. A stop that fails for a Live preview is tried again after 5 seconds, then 10, up to a period.
- `authorization_decisions` gains `run_id`, `remote_grant_id` and `coalesced`, and the API returns `run` and `remote_grant`. Older rows name neither and are left alone.
- A missing row no longer means a read went unchecked. The decisions panel and `docs/authorization.md` say so.
- The audit lock is per Tenant. The only reader of the sequence cursor filters by Tenant, so it still never skips.
- `tool.invoke` and `model.infer` stay on the record for every call, so only which step re-read a resource is lost.
- A Continuation Check also keeps `workspace.read`, which costs no statement beyond the owner it already loads.
- The last check time lives in the loop's memory. A restart adds one check, and checks at once, so a revocation made during downtime is found immediately.
- Amends ADR 0054, ADR 0070 and ADR 0112.

## Amendment on 2026-12-16 for auxiliary denials

A worker can ask the same policy question for many sources in a single
step. Keep Read Coalescing for allowed reads. Count equivalent auxiliary
denials within a step, keeping the Tenant, Run or Remote Grant, subject,
action, resource, policy revision and reason distinct. Record each actual
request refusal and each denial that stops a Run separately. An
unconfirmed answer is never a denial.

Count evaluations separately from reuse of a verdict. Checking once and
reusing the answer for 359 other entries gives one evaluation and 359
reuses. A new Read Recheck evaluates again.

Make the first denial durable immediately. Append increments before any
external effect and at step end. Retries cannot add the same increment
twice. A reader that already passed the first record can then see the
increments. On interruption the saved counts are lower bounds. This
admits loss of recent unsaved counts while keeping required evidence
durable before an effect. Older clients see decisions only. They must
never interpret a count update as another refusal.
