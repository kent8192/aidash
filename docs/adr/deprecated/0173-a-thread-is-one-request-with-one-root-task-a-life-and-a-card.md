---
status: deprecated
---

# A Thread is one request, with one Root Task, a life of its own and a Card

Decided on 2026-12-01 and 2026-12-02 in the topology grilling (#1271, decisions 1 to 12 and 37 to 40). ADR 0140 made the Thread the container that took over from the Workspace: every Task belongs to one, and a Thread "may hold several Root Tasks over time". A person had to name an Agent to start one, a Duty kept one Thread for all its Tasks, and nothing showed what the Threads of a Node were doing. Messages between Agents were written into a Thread but delivered along the Task tree, so a Thread recorded an exchange without carrying it.

## Decisions

- **A Thread is a board on which its Participants send and receive.** A Participant is a person, an Agent or another Node. A Thread may hold other Threads, and every link between Participants is a Thread (ADR 0175).
- **A top-level Thread is one request.** It holds exactly one Root Task and lives as long as that Root Task. A new request is always a new Thread. People, Duties and other Nodes open Threads; an Agent does not, and proposes one to a person instead.
- **A Thread closes when its Root Task is completed, cancelled or abandoned.** A failed Root Task can be retried, so its Thread stays open. A closed Thread is read only.
- **Writing in a closed Thread asks to reopen it.** Whoever may write in it may ask. The Conductor (ADR 0174) decides: when the message continues the request, the same Root Task returns to planning and the earlier completion stays in the record; when it does not, the Conductor declines and suggests a new Thread.
- **A closed Thread is archived after 30 days and deleted 365 days after that.** An archived Thread leaves the Kanban, stays read only, can still be found and referenced, and cannot be reopened. A Tenant may shorten the 365 days. A Thread that never closes is never archived.
- **A request refers to another Thread with `@`.** `@T-123` names a Thread of the same Node by its Card number. The new Thread receives the other's title, request and final answer as they were at that moment, at most 2,000 characters each, and its Conductor reads more when it needs to. Only a Thread the requester may read can be named. This is how context crosses Threads; a message does not.
- **A Thread a person may not read does not exist for them.** It appears in no list, search or Kanban, and no answer tells "absent" from "not yours". A Node chooses who may read a new Thread by default: its creator (the initial value) or every member of the Node. A nested Thread has the visibility of its top-level Thread, and the requester reads and writes every Thread of their own request.
- **Each Node has a Kanban.** Every top-level Thread a person may read is a Card, numbered within the Node, in one of five columns: planning, your turn, doing, stuck, ended. "Your turn" is derived from the questions and approvals that wait for a person. The ended column holds 30 days, and a Card says whether it was completed or cancelled. Work that arrives from another Node is a Card too, marked as such.
- **A Duty's Tasks are Threads of their own.** Each Task a Duty starts opens a Thread and a Card; a Duty's Cards form one stack. The Duty itself, not a Thread, holds its memory and its notices.
- **Memory and search follow the request.** Built-in Memory is shared across a Tenant for the same Agent, and recalls only facts whose source Thread the requester may read. An Agent searches its whole Card and the Threads it references; a person searches every Thread they may read.
- **Delivery and record are separate.** Inside a Node, NATS carries the notice that something happened, and the database holds the content and the record of who read what, written together.

## Considered Options

- **Keep one Thread for several requests, and give each request a team.** Rejected: a Thread that outlives its requests has to own state between them, which is what made it more than a record.
- **Let a follow-up start a new Root Task in the same Thread** (the behaviour PR #1251 added). Rejected in favour of reopening: one Thread, one Root Task and one Card stay the same thing.
- **Show every Card's title to every member of a Node.** Rejected: a title is the requester's text. Without the right to read a Thread, a person does not learn that it exists.
- **Call an attempt a Sprint.** Rejected: a sprint is a team's time box, and the word sits too close to Stint.
- **Treat a message to another Thread as Federation.** Rejected: Federation is signed traffic between Nodes with identities. Inside a Node, reading another request is a reference, and handing it work is a new Thread.

## Consequences

- ADR 0140 is amended: a Thread no longer holds several Root Tasks, a Duty no longer owns one Thread for all its Tasks, and Threads nest again, as boards inside a request rather than as replies. Access still is decided per Thread.
- `TaskStatus::can_transition` gains the way back from completed, cancelled or abandoned to open, used only by reopening.
- Until every Thread can start from a saved Topology (ADR 0176), a Thread started with an Agent target, a Duty's Thread and the Tenant Configurator's Thread keep the behaviour of ADR 0140. Such a Thread is called direct, and one started from a request alone is called conducted. The two exist side by side through the first two stages of #1271.
- The Subnode's own Thread (ADR 0110) becomes one of the nested Threads of the request.

## Amendment 2026-12-05: an idle failed Thread closes

#1271 decision 4 was amended. A failed Root Task kept its Thread open forever, and a Thread that never closes is never archived, so failed requests nobody returned to piled up in the stuck column. Now a conducted Thread whose Root Task has _stayed_ failed for 30 days with nobody writing anywhere in its Card is closed as abandoned, and its 30 days to archive start then. The 30 days count from the later of the moment the Root Task entered failed and the last write in the Card, so a recent failure is never closed just because the Thread has an older write. The Thread records when its Root entered failed and clears that record when the Root leaves failed, so reopening a Thread and failing the Root again starts a fresh 30 days instead of closing at once. The Card announces the closing time only during the last 7 days; any write restarts the 30 days. A Thread with an open question or approval that a person can still act on is never closed this way, because a decision only a person can make is still owed. A question whose Run no longer waits for it and that names no participant is owed by nobody, so it neither shows the Card in "your turn" nor keeps the Thread open. Tasks still being worked on below the Root Task keep the Thread open until the next sweep.

## Amendment on 2026-12-20 (#2075)

[ADR 0253](../0253-task-settlement-typed-failures-and-deliverable-lineage.md): Retrying a failed conducted Root Task evaluates live resume-time eligibility (`AuthorizedResume`) from the immutable Task Settlement and current Run/Task/external-effect state rather than requiring a prior Completion Message (#1621), advancing the existing Run and resetting the Task to `RUNNING` atomically. A Correction Request against a Deliverable of an already-closed Root uses a dedicated correction entry point and marks the closed Root's Card and Reports without automatically reopening the closed Thread.
