---
status: accepted
---

# Wake Workers and Runs with Core NATS

An idle Worker can spend time asleep after work becomes ready. A busy
Worker may already be executing the Run that a teammate just mentioned.
These cases need different responses.

Keep Messages, unread Notices, Board positions and work eligibility in
PostgreSQL. After a change commits, use [Core NATS](https://docs.nats.io/learn/core-nats/)
to signal that a Worker should check for work or that the harness should
check a Run's Inbox. Send only the identifiers needed to route the signal
and locate the change, such as a Notice ID and its destination. Check
current access in PostgreSQL before reading the content. Receiving a
signal grants no execution rights and leaves the Notice unread.

For Shared Tasks this replaces the JetStream activation path described
in [ADR 0167](0167-the-activation-stream-holds-one-message-per-unsettled-activation.md)
and the transport in [ADR 0257](0257-activation-scans-discover-candidates-read-only-and-sleep-until-due.md).
Keep bounded recovery scans and deadline checks. These routing decisions
apply to Worker wakeups and Run Notices only.

This decision also amends how Shared Tasks apply three earlier decisions.

- Present direct questions and mentions at the next safe opportunity,
  which may precede the next turn specified in
  [ADR 0290](0290-duties-deliver-events-to-ordinary-tasks.md#notices).
- Amend the ACP rules in
  [ADR 0291](0291-unified-agents-and-shared-context-over-acp.md).
  An approved Goal revision can interrupt inference, and only specific
  unread Notices require another turn at `EndTurn`.
- Exempt a Peer Wait within its deadline from the overdue wait rule in
  [ADR 0293](0293-run-monitoring-and-derived-run-alerts.md) and add an
  alert for Notice delivery that blocks progress.

## Routing and recovery

Separate subjects by Deployment, namespace and Cell. Within each scope
use four routes.

| Change                | Who should check the committed state                                                                   |
| --------------------- | ------------------------------------------------------------------------------------------------------ |
| A Run has news        | The Worker executing that Run                                                                          |
| Work is ready         | A Worker with available capacity in a [queue group](https://docs.nats.io/learn/core-nats/queue-groups) |
| Worker demand changed | The always-on server that reports demand to KEDA                                                       |
| Stop or access loss   | Every affected Worker and Gateway                                                                      |

After a commit, publish a signal directly. A crash between commit and
publication can lose the signal. Periodic reads of the committed state
cover that gap, so these signals need no outbox or JetStream replay.
Measure publish failures. A queue group chooses a subscriber without
knowing how many Slots it has. Join the work queue group only while
the Worker has a free Slot. On rejoining, recheck PostgreSQL. Keep
listening for active Runs and enforcement signals even when full.

One commit can make many Runs eligible. If a Worker fills its Slots and
eligible work remains, signal the queue group again immediately. A Worker
that receives the signal as it fills up must also pass it on. Leave
the group before relaying. Each recipient checks current capacity and
eligibility. If nobody is listening, the next Worker to join will
discover the remaining work from PostgreSQL.

Order changes strictly by commit within the Task. Independent Tasks need
no new common ordering. Preserve the existing shared stream guarantees of
[ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md#one-publication-rule-for-all-event-writers).
Resuming a Task or Workspace event stream with `Last-Event-ID` must
recover every committed event, including concurrent late commits.
Keep the shared sequence lock at publication for every event that advances
a stream cursor, including Run Activity events. Narrow the business locks
independently. A heartbeat or presentation update that publishes no event
needs no stream sequence number.

A Worker must verify its execution generation before acting. A successor
loads outstanding Notices from PostgreSQL. Deduplicate retries by Notice
ID. Keep interruption limits and pending Notices across Worker changes.

## Addressing a Message

Use explicit Run IDs for delivery. In the composer, choosing an Agent
with `@` selects a specific Run. Display names can repeat. This
`message_post` call addresses one Run about work a peer has finished.

```json
{
  "body": "I finished checking this input. The results are on the Board.",
  "recipient_run_ids": ["c180366d-cf13-45a0-a037-b75e3d396455"],
  "priority": "urgent",
  "reason": "duplicate_work"
}
```

Validate that recipients are current Participants of this Task. If a
sender addresses a Run that has ended, tell the sender that the Run
has left. Never forward a Notice to its replacement. A replacement can
read the Board and published Artifacts.

Only the addressed Runs get a Notice for a directed question. Summarize
an open question for all other Participants. Both remain visible and
searchable in the Task conversation. Text alone, including a quoted
`@UUID`, cannot address or interrupt a Run. Preserve the type of a
Task-wide event such as a Goal revision independently of its text.

## Shared and individual delivery

When 1,024 Participants each ask one open question, copying each question
to every other Run would produce 1,047,552 individual deliveries. Store
each Task-wide event once. Track each Run's position and account for
when it joined and whether it was a recipient. Keep individual delivery
records for direct mentions and replies.

Advance a Run's position through consecutive events presented to it or
addressed elsewhere. Record exceptions by Run and event ID for early
presentations and priority downgrades. If the Agent sees urgent event 11
before deferred event 10, keep 10 unread and remember the presentation
of 11. Once the gap closes, advance through 11 without interrupting
again. Preserve the outcome for replay even after the position passes it.

Record presentation when a Notice becomes part of the durable context
for the Agent. Set `presented_at` on individual records. A replay of the
context may show a Notice again. Presentation does not establish that the
Agent acted on it.

Group normal signals by Task over an initial 50 ms window. Preserve
the underlying events. Send high priority signals promptly to affected
Workers. Dispatch urgent and enforcement signals immediately.

## Presenting a Notice

Keep Notices separate from the recorded tool result, including when
they accompany an ACP coordination tool response. Both engines use the
same priorities.

| Priority | Examples                                                      | Delivery                                                      |
| -------- | ------------------------------------------------------------- | ------------------------------------------------------------- |
| `normal` | Progress, findings                                            | Summarize for the next turn.                                  |
| `high`   | Questions, mentions, replies                                  | Present at the next safe opportunity.                         |
| `urgent` | Duplicate work, an invalid premise, an approved Goal revision | Interrupt inference when safe so the same Run can reconsider. |

Require a reason and exactly one recipient Run for an urgent Message
from a Participant. Reject requests with zero or multiple recipients. Only
the Requester and Aidash may send an Urgent Notice to all Participants.
Check permission and group identical Notices before applying the limits.

In any 30 seconds, initially allow one urgent request per sending
Participant and one interruption per receiving Run. Treat excess requests
as `high`. Give accumulated urgent information first place when inference
resumes.

After a peer interrupts a Run, downgrade urgent requests from all peers
to `high` until both 30 seconds have passed and the Run has completed at
least one subsequent inference. Require evidence of completion on both
engines. A tool response, a cancelled turn or a Worker change cannot lift
this protection. A 90-second inference must be able to finish even if
peers write every 30 seconds.

When the Requester approves a change and the new Goal revision commits,
Aidash sends an Urgent Notice to every Participant, regardless of peer
limits. A proposal alone has no such effect.

Apply one Notice budget for excerpts and summaries across the entire
turn, including all ACP coordination tool responses. Use the smaller
of 5% of the context window and 4,096 tokens. When exact counting is
unavailable, bound the rendered text by UTF-8 bytes.
Use 8 KiB when the context window is unknown. Under
[ADR 0245](0245-provider-responses-are-the-only-context-and-output-limits.md),
local sizing must never prevent inference.

Reserve space for essential Urgent Notice and Goal revision information.
On each ACP coordination response, report new urgent information and
Goal revisions even if the turn's text budget is exhausted. Use a bounded
indicator with the latest affected Notice IDs and current Goal revision
number. Allow explicit retrieval of the outstanding Notices. An indicator
alone leaves the underlying text unread and does not reset the budget.

Limit each Message excerpt to 500 characters. Summarize Board updates by
kind and include the ten latest Message IDs when available. Group repeated
information about the same cause. Give older Notices a turn even under
continuous arrivals. Keep deferred Notices unread, including when a later
Notice was presented first. Support search and paginated retrieval of
the full authorized history.

Receiving or presenting a Notice, or interrupting a Run for one, does
not count as work progress. Leave the stall clock running.

Reserve `interrupt` for system enforcement. Stops and access loss apply
immediately, independently of these limits and of Notice delivery under
[ADR 0290](0290-duties-deliver-events-to-ordinary-tasks.md#notices).

## Interrupting work

Request cancellation only when the harness can establish that the
current inference is safe to interrupt. An ACP turn can span many model
calls and local writes. A quiet tool event stream cannot establish safety.
If cancellation is unsafe or safety is unknown, present the Notice at
the next safe boundary, such as a coordination tool response, and record
the delay.

After cancellation, start a new inference in the same Run with the new
information. Discard partial output and incomplete tool calls. Keep
confirmed tool results and work. Account for the original attempt even
if its receipt arrives late. Cancel reads, shell commands and Python
execution only when the harness can establish that cancellation is safe.

Resume an External Agent in the same ACP session when possible. If the
session cannot be restored, start a new session for the same Run from
saved state. Match an intentional cancellation to the Notice, execution
generation and turn. It neither counts as a failure nor triggers a retry
delay. Recheck authority and Task state before resuming.

Let a database transaction commit or roll back first. Cancel changes
planned before an Urgent Notice or a Goal revision only when they are
known to be unsent. Require a fresh decision and authorization before
sending. If dispatch was authorized but delivery is uncertain, treat the
operation as potentially sent. Reconcile the original outcome before
acting on it. Never resend on uncertainty. Preserve receipts, unknown
outcomes and charges under
[ADR 0286](0286-work-claims-have-bounded-ownership.md).

## Continuing a Participant

Offer `participant_list` to Participants on both engines for the current
Task. For each Participant show the Run ID, Agent name and specialty,
execution state, announced work, Work Claims, published Artifacts and
reason for waiting.
Keep private conversations, prompts, Scratch Space and the human-facing
Run Activity history out of this tool.

Both engines check the Run Inbox and decide natural retirement in one
transaction. Give the same Run another turn only for an unread question,
mention or reply directed to it, or an unread Goal revision. Respect
explicit retirement and Task completion.

Summarize each batch of open questions once by count and latest Message
IDs. Keep the originals searchable. Open questions, progress and findings
alone never force another inference. A direct mention or reply in the
same Message still counts. Otherwise 1,024 simultaneous open questions
could keep every Participant working just to read the other 1,023.

Keep Notices for Runs waiting on a person or external operation without
releasing those waits. Messages cannot revive retired Runs or reopen
completed or cancelled Tasks.

## Peer Wait

Give both engines a `peer_wait` tool. Keep `task_wait` for Duty events.
The caller supplies `any_of` conditions and an optional `timeout_seconds`.
Initially allow 1 through 1,800 seconds, defaulting to 300. For example,
a Participant can wait for a reply or for version 2 or later of a result.

```json
{
  "any_of": [
    { "kind": "reply", "message_id": "3f1fcf80-5c64-4f65-816a-5070b5293ca0" },
    {
      "kind": "artifact",
      "artifact_id": "ede83276-ed2b-47c3-93ac-5f423f395758",
      "minimum_version": 2
    }
  ],
  "timeout_seconds": 300
}
```

Also support a Message from a specific Run, a mention of the waiting
Run, the release or expiry of a Work Claim generation and elapsed time.
Record the Task event order. In one transaction, check the conditions,
reject an inescapable cycle and register the wait. A reply that arrived
just before registration counts. If the Run actually enters Peer Wait,
release its Slot and every Work Claim it holds in that transaction.
Normally publish intermediate work as Artifacts before calling
`peer_wait`. Return a structured reason on refusal or resumption.

- The first match, deadline or Urgent Notice makes the same Run eligible.
  Urgency overrides the Peer Wait even when no condition matches.
- If a specific Run ends, record which conditions became impossible.
  Report a withdrawn Artifact as unavailable. Continue waiting while
  another condition remains possible. If none is possible, resume at once.
- When a claim ends, report the generation that ended. Preserve the
  arrival order of eligible peers waiting for that claim even while
  they have no Slot. Give them priority over the previous holder.
  Offer the next peer a chance if the first fails to resume. Each must
  still acquire the claim explicitly.

Exclude a Peer Wait within its deadline from the five-minute overdue
wait alert. Pause the stall clock while waiting. Carry accumulated
running time and any stall warning across waits. Entering, leaving or
timing out of a wait does not establish progress.

After three consecutive timeouts on the same conditions without progress,
refuse another such wait by that Run until it makes progress. Reordering
conditions or changing the timeout does not create a different wait.
Explain the refusal so the Participant can change approach, continue
other work or retire. Timeouts alone never retire a Run or consume a
review round. Follow the existing
[review process](0283-agents-share-a-task-and-choose-their-work.md#participation-and-completion)
only after everyone retires and pending judgment finishes. Preserve
outstanding waits for people and external operations.

## Finding work

Discover work once per Worker Pod across its Slots. Use indexed reads of
eligible work and upcoming deadlines. A signal narrows the recheck to the
affected scope. Bound each recovery pass and continue from where it left
off. Eliminate full Workspace scans by individual Slots.

Share execution opportunities fairly across Tenants and rotate among
their Workspaces and Tasks. Give older work increasing priority and use
spare capacity when other Tenants have no work. Urgency never overrides
admission limits. Apply the same Tenant-first allocation to work database
connections under contention. Creating more Workspaces cannot increase
a Tenant's share. Protect the control and recovery pools under
[ADR 0152](0152-tenant-work-shares-database-connections-during-a-shortage.md).

## Transaction scope

Lock only the rows needed to decide and commit each change. Use scoped
reads and writes on the following paths. Today a single change can lock
the Tenant, Workspace and all its Tasks and copy the whole Workspace.

| Operation                               | Consistency to preserve                                                           |
| --------------------------------------- | --------------------------------------------------------------------------------- |
| Message, Notice and presentation        | Task order, recipient eligibility and each Run's unread position                  |
| Run acquisition, updates and heartbeats | Current execution generation, lease and admission limits                          |
| Work Claims and Artifact publication    | Current holder, claim generation, expiry and exact published version              |
| Peer Wait and existing wait resolution  | Atomic registration and matching, one resumption per wait                         |
| Usage records                           | One settlement per original attempt, including late receipts                      |
| Worker demand                           | Count eligible work once, account for deadlines and discover work at zero Workers |

Coordinate at Tenant scope when a decision depends on shared limits
or authority. Preserve access checks under concurrent revocation, the
[isolation rules](0284-start-with-independent-workspaces-and-a-new-database.md#tenant-and-workspace-isolation),
[lock order](0256-database-locks-follow-a-typed-repository-wide-hierarchy.md)
and [spending rules](0285-sharing-and-spending-follow-the-workspace.md#spending).
Recheck the decision on retry. Keep external effects outside transactions
and prevent duplicate dispatch.

## Scaling and outages

Wake idle Workers when work becomes eligible. When no Worker is listening,
the always-on server reports durable demand through a
[KEDA External Push Scaler](https://keda.sh/docs/2.21/concepts/external-scalers/).
Keep periodic checks alongside push. KEDA retains sole control of scaling under
[ADR 0287](0287-scale-execution-capacity-independently-of-participation.md).

A subscriber can miss a signal even when the broker is healthy. Recheck
PostgreSQL periodically for unread Notices, eligible work and deadlines.
Apply the same recovery target to every missed signal, including a
publisher crash after commit and gaps during reconnection.

Time can make work eligible without a new commit. Even at zero Workers,
the server looks up the earliest relevant deadline using an index and
sets a timer. Recompute it at startup, on reconnect, on demand changes
and after each expiry. Recheck for earlier deadlines even if the signal
was lost. At expiry, recheck eligibility and report demand to KEDA.

| Failure                   | Response                                                                                             |
| ------------------------- | ---------------------------------------------------------------------------------------------------- |
| NATS unavailable          | Keep accepting and executing work. Discover changes from PostgreSQL.                                 |
| KEDA push connection lost | Keep periodic demand checks running.                                                                 |
| Demand API unavailable    | Preserve running Worker capacity and alert operators. Missing demand data cannot establish idleness. |
| PostgreSQL unavailable    | Stop granting new execution rights and dispatching changes.                                          |
| Service restored          | Recheck outstanding Notices, deadlines and execution authority before acting on stale work.          |

## What people can see

Extend RunsView and Graph View with directed communication, Peer Wait
dependencies and interruptions, both live and in replay. Distinguish
pending, presented and downgraded Notices. Let people open the original
Message. Keep the recipient, priority and outcome with the Task. Refer
to the original content instead of copying it. Apply the
[Run Activity rules](0291-unified-agents-and-shared-context-over-acp.md)
to visibility, withdrawal and detail. Diagnostic detail expires 30 days
after the Task ends. Core NATS signals have no persistent history.

Add delivery latency, interruption counts and waiting states to
[Monitoring](0293-run-monitoring-and-derived-run-alerts.md). Report
disconnects, reconnects and delays through aggregate operator telemetry.
Derive a Run Alert when a delivery delay blocks progress. A broker outage
alone warrants no user alert while fallback keeps the Run progressing.

## Upgrading an existing Workspace database

Use a planned maintenance window for this transition. Drain and stop
writers, apply additive Workspace migrations and preserve Runs, unread
Notices, waits, Artifacts and billing records. Resume from committed
state. Subsequent ordinary rolling updates must keep working. Continue
to refuse databases from before the Workspace release under
[ADR 0284](0284-start-with-independent-workspaces-and-a-new-database.md#compatibility).

## Release gates

Collect a baseline before changing the implementation. Compare database
load and throughput under identical conditions before and after the
change. Each applicable p95 threshold below must pass. Report Pod
startup and model response time separately. Investigate a missed
threshold and keep the agreed target. Measure normal delivery, individual
signal loss and broker outages separately. For the cancellation target,
include only Urgent Notices that pass the limits and arrive during
inference known to be safe to interrupt. Report sample counts per engine,
downgrades, deferral counts and time to safe presentation. An empty
sample does not demonstrate that a target was met.

| Interval                                                                   | Target |
| -------------------------------------------------------------------------- | -----: |
| Database commit to receipt by a running harness                            | 100 ms |
| Commit of a qualifying Urgent Notice to inference cancellation request     | 250 ms |
| Work becoming eligible to an idle Worker beginning acquisition             | 250 ms |
| Work becoming eligible at zero Workers to activation request reaching KEDA |    1 s |
| Committed change to discovery through PostgreSQL after any missed signal   |    5 s |

Measure zero-Worker activation from the commit or deadline that makes
work eligible, even when no signal is published. The five-second
recovery target does not extend the one-second activation target.

Require zero lost Notices, duplicate charges, repeated external effects
and isolation violations across Tenants and Workspaces. Exercise focused
regressions in ordinary PR CI and run the large workloads in a dedicated
environment.

## Required checks

- Run deterministic models on real infrastructure with 1,024 concurrent
  Runs on one Task, then 1,024 across Tenants. Include a burst in which
  every Participant posts at once. Prove actual concurrent execution
  from observed Run intervals. Configured Slots alone cannot establish
  concurrency. Measure latency, throughput, database work, lock contention
  and how long each Tenant waits.
- Make many Runs eligible in one commit with uneven free capacity across
  Pods. Check acquisition across idle Workers, including a first recipient
  that just filled its last Slot. Resume both event streams from
  `Last-Event-ID` across concurrent late commits.
- Kill a Worker during inference, immediately after notification and
  during wait registration. Check recovery of the same Run, outstanding
  Notices, original charges and external effects.
- Disconnect and reconnect NATS, drop signals and crash the publisher
  after commit. Verify progress from zero Workers and through fallback.
  Separately start from zero with only a due Duty, a Peer Wait timeout
  or a lease recovery deadline. Move a deadline earlier and lose the
  signal. Measure from eligibility in each case.
- Break push and the demand API separately. Check periodic activation,
  capacity protection and operator alerts. Interrupt PostgreSQL and verify
  that changes stop until authority can be confirmed again.
- Exercise the maintenance upgrade with pending work and a later rolling
  restart. Check unread positions and billing before and after both.
- Revoke access during concurrent updates. Race lease takeover, publication,
  wait resolution and late receipts. Verify isolation and original effects.
  Commit a Goal revision between dispatch authorization and confirmation.
  Verify that uncertain operations are reconciled without resending.
- Send a directed question, an open question and quoted mention text.
  Check recipients, replacement Runs, the shared turn budget, retained
  unread Notices and stall detection during sustained delivery.
- Let all 1,024 Participants ask open questions. Check that these alone
  cannot delay retirement. Race a directed reply with natural retirement.
  Present event 11 before 10 and restart. Verify that 10 is still unread
  and 11 cannot trigger a second interruption.
- Alternate senders every 30 seconds during a 90-second inference. Check
  that the next inference can finish after a peer interruption. Exercise
  sender limits and reject an urgent request from a peer to several Runs.
  During protection, check that an approved Goal revision can interrupt
  safe inference and that a proposal alone cannot.
- Exhaust the text budget early in a long ACP turn. Deliver a later
  Urgent Notice and another Goal revision during a local write. Check
  safe deferral, identifiers, retrieval and unread state. Separately
  cancel safe inference and resume without a failure or retry delay.
- Exercise circular waits and independent ways out of a wait. Check that
  a refused wait gives a reason and valid waits still resume.
- Keep a Peer Wait open past five minutes but within its deadline.
  Check alert suppression, claim release and arrival order without a
  Slot. Time out three times without progress while another Participant
  works. Check refusal of the repeated wait, preserved stall time and
  unchanged review count.
- Separately exchange real Messages between an internal Model, Claude
  Code, Codex and Antigravity. Verify presentation, interruption and
  resumption in the receiving Run and the visible history.
