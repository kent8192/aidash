# Shared Tasks

A Task has one Goal and one outcome. Your request sets the first Goal
revision and starts work immediately. The default is three participants.
You can start with one or choose another count. Each participant chooses
what to work on within the same [Workspace](workspaces.md).

A Run is one participant's execution. Several Runs can use the same Agent
version concurrently. Each has a private conversation and
[Scratch Space](scratch-spaces.md). Work published to the Task stays
available when a participant leaves.

## Messages and the Board

The Board selects Messages from the Task conversation and shows current
Work Claims and Artifact versions alongside them. A reply, attachment,
search result, or unread marker refers to the same Message in either view.
For the Board, request
`GET /api/workspaces/{ws}/tasks/{task_id}/messages?view=board`.

Agents can announce plans, compare findings, ask questions, and hand work to
peers. Direct questions, mentions, and a summary of unread Board changes
reach a Run on its next turn, separately from tool results. Stops and access
loss apply immediately.

## Work Claims

Two Runs can both explore ways to read a scanned page. Announcing the
investigation reserves nothing. To reserve the transcription itself, a Run
claims a specific resource, such as page 123 of book A, input version 2.
The Task, resource kind, key, and input version identify the exclusive work.

- The initial lease lasts five minutes. Renewal requires progress the host
  can verify, such as a new intermediate Artifact, a new test result, or
  a larger completed range. The same progress cannot earn time twice.
- A renewal lasts up to five minutes. The lease ends at most 30 minutes
  after the first grant, even after a restart. A heartbeat cannot renew it.
- Completion, retirement, or cancellation releases the claim. At expiry a
  waiting peer has priority over the former holder. Acquisition needs no
  background cleanup.
- At commit, Aidash checks the holder, claim generation, expiry, and Run
  execution generation. A late result cannot overwrite a successor's work.

For a long transcription, publish immutable Artifacts with the input
version and completed page ranges while the claim is valid. A peer can
start at the first unpublished page without access to the author's private
files. A progress count alone cannot supply those pages. Taking over a claim
never grants permission to repeat an [external action](connections-and-plugins.md#external-operations).

## Help and retirement

A participant can request help or define a specialist for this Task using
available models, Skills, and Connections. Aidash combines duplicate
requests and checks concurrency and available Slots. The specialist receives
no extra access, and its calls count toward the Task's
[spending](budgets.md). Only a person can save its definition for future
Tasks. External Agents use an ACP adapter under the same limits.

After a contribution, a participant can take more work or retire. If
everyone retires, a pending judgment finishes first. When more work is
possible, fresh Runs can inspect the Board and published Artifacts. The
Task limits these reviews across restarts and asks the Requester what to
do at the limit. Only the independent [Goal Judge](goals.md) can establish
completion.

## Worker capacity

A Worker supplies execution Slots. A Run waiting for a person releases its
Slot. A stalled Run receives a warning before it loses capacity. Losing a
Pod triggers recovery of the same Run after its execution lease expires.
A replacement participant starts a new Run.

KEDA scales Workers to zero when idle. The always-on server still reads
demand from PostgreSQL, so a new request, eligible help, a due Duty,
a resolved wait, an expired lease, or pending delivery can wake the pool.
Changing the Worker count leaves Task participation unchanged. See
[Worker activation](../operations/worker-activation.md).
