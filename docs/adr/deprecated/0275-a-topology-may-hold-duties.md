---
status: deprecated
---

# A Topology may hold Duties

Decided on 2026-12-13 and 2026-12-23 in the grillings of #1659 (decisions 5 to 8, 12 and 14). A team often needs something that keeps watching while it works: a mailbox that receives the reply, a check that runs every hour. Until now the Conductor added a setup Task whose Agent created a Duty by hand and named the awaited event in `duty_observation` ([ADR 0177](0177-tasks-choose-their-own-topologies-and-declare-dependencies.md)). The Duty was missing from the document, so nobody could read which one a team relied on, a Playbook could not carry it, and nothing ended it when the work was over.

## Decisions

- **A document lists its Duties beside its Participants and Threads,** in `duties`. A Task Plan entry and a Playbook Task each hold a Topology, so all three documents gain them at once.
- **A Duty Seat is a Duty Aidash creates and ends.** Applying the document creates it, as the person the Thread works for. It ends for good when the document drops it, its team stops or the Root Task ends: its waiting events are skipped, its open work is cancelled, and nobody can resume it, edit it or take it over. Its settings and history stay. It does not count toward the number of Duties a Tenant may have once it ended.
- **A Duty Seat is written as a Duty template and wakes by time or by its Watcher only.** A webhook needs a secret that a person sets up at the other end, and a Seat ends without that person.
- **A standing Duty is named by its id.** It must be the person's own and active. It outlives the Thread.
- **A Playbook may leave a standing Duty open.** Whoever uses the Playbook chooses one; as written, it cannot start before that. A Playbook published to the Marketplace always leaves them open, because an id means nothing in another Tenant.
- **A Duty may state the event the Conductor waits for,** in words and as exact payload fields. The Card cannot finish while such an event is outstanding. The Conductor stops waiting by changing the document.
- **A standing Duty may receive the team's result** (`send_result`) as an event with source `thread_result` when the team's Task ends. It continues the chain of causes, so work that starts work from its own results stops at the limit of [ADR 0214](../0214-every-event-is-recorded-first-and-a-duty-trigger-is-a-subscription-to-recorded-events.md). A Duty never receives the result of a Task it started itself, since it learns of that already. Dropping `send_result` only gives up results that have not been reached yet.
- **A document that holds Duties needs the approval `duty_create` needs.** It gives a script or an Agent standing work in the person's name.

## Considered Options

- **Keep `duty_observation` beside `duties`.** Rejected: two ways to wait for the same event, one of which hides the Duty. Aidash has no deployment to migrate.
- **Let a Duty Seat outlive the Thread when something still uses it.** Rejected: its lifetime could no longer be read from the document.
- **Pause a Duty Seat at the end instead of ending it.** Rejected: a paused Duty asks its Requester to decide something, and there is nothing to decide.
- **End the Duty in the transaction that applies the document.** Rejected: that transaction holds the Task, and every other writer locks the Duty first (ADR 0256). It marks the seat, and the scheduler ends the Duty in its next pass.

## Consequences

- This amends ADR 0177: `duty_observation` is gone from a planned Task, and a Conductor that read the earlier guide must write `duties` instead.
- A Duty Seat may start one more piece of work between the end of its Thread and the scheduler's next pass. That pass cancels it.
- Only a Conductor on the person's own Deployment can apply a document with Duties, because a Duty acts as a person of its Tenant.
