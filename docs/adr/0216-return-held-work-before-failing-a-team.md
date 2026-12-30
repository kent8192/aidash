# Return held work before failing a team

Decided on 2026-12-12 in #1521 and #1524. This amends [ADR 0175](deprecated/0175-a-team-is-a-topology-document-that-the-host-validates-whole.md) and [ADR 0177](deprecated/0177-tasks-choose-their-own-topologies-and-declare-dependencies.md). It covers work held by the team's own members and Node seats. A Work Queue item settles its Participants' work inside the item, including its own Host Return ([ADR 0209](deprecated/0209-each-work-queue-item-runs-its-own-internal-topology.md)).

## Context

A Participant finished reading a page and put the transcription in its final message. It never called `work_return`, so the Conductor saw a failed Task with no explanation. In another run, a dispatcher finished without putting any work on its queue. The collector waited indefinitely for input that could no longer arrive.

A final answer ends a Run. The team still needs to know who holds the work and where the answer belongs.

## Decision

1. Before judging the Goal, remind a holder that tries to finish to pass, enqueue or return its work. Give at most two consecutive reminders. Reset the count only when the held pieces change. The shared turn-end check covers Agents and ACP. A remote Node receives no reminder.
2. On successful completion with nonempty final text, attempt a **Host Return** for each held piece. Use the same Completion Message for every piece and its own return address. Answer an Ask at its return address. An Exit Point returns the Conductor's work to the Conductor. Otherwise pass the work along its sole eligible route: one enabled, writable Pass that is not a loop choice and does not enter a Work Queue. The host cannot choose among several destinations or invent queue items. A Node receiving the work gets the Completion Message and its attachments as pinned inputs, because a Node cannot read an unpinned file.
3. Mark the notice with `returned_by` set to `host` and reference the Completion Message by ID. Leave its files on that Message. The member's Task remains completed. The Conductor reads the Message and decides whether to confirm the result.
4. Work becomes **Orphaned Work** if no Host Return is possible or if the holder fails, declares `could_not` or is cancelled. A Run awaiting Lease Recovery still owns its work. A turn ending with only tool calls has no final text. In that case the reason reads `ended without work_return and without a final message`. Record the failure on the holder's Task, fail the team and wake the Conductor. Stop other members and queued work as for a team stop. Keep partial output in the Scratch Space.
5. Journal both outcomes. A Host Return is a `HostReturned` route event and Orphaned Work is an `Orphaned` stop that names the holder's Task. A journal re-read therefore keeps the failed team and its cause. The Conductor retries with `task_plan_apply`.

## Consequences

The Task Plan identifies each member, its Task, status, outcome and reason. The plan and wake changes give the Thread and Completion Message IDs. The plan owner can read a member's Message through the Card's Subnode with `thread_read`. The plan carries no message excerpt. A missing outcome means the member made no declaration.

A retry can now use the recorded failure reason. A Host Return preserves the answer without making the host judge its quality. Unconditionally accepting a final answer could deliver the wrong result, and always failing a holder would discard useful work.
