---
status: deprecated
---

# The Conductor plans how work moves between Topologies

Suppose one writer has a single assignment to draft nine chapters. The writer has finished two chapters and asked a reviewer a question about the third. Adding three writers to the [Topology](0175-a-team-is-a-topology-document-that-the-host-validates-whole.md) tells the host who can work together. It still needs to know who owes the remaining chapters and what happens to work already under way.

## Decisions agreed on 2026-12-13

The Task Plan says what each Task must deliver and which results it needs. The Topology says who works together and how. A **Topology Migration** says what happens to existing work when the structure changes.

Every update to a running Topology follows the same validation, history and recovery rules. The host defines the migration schema and the operations it can validate and carry out. The Conductor writes the plan alongside the new Topology, choosing the operations and explaining the change. It can omit the mappings altogether when the host can verify that all existing assignments can continue unchanged.

This amends the live update rules in ADR 0175. The Conductor names the starting revision and records the Topology Request or the observations that prompted it to act on its own. A Participant can leave the new revision while still serving earlier work. The requester's authority, approval requirements and Budget still apply. A migration grants no access.

### When to reconsider the team

Keep the [existing reasons to wake the Conductor](0195-a-waiting-conductor-wakes-only-for-its-tasks.md). Also wake it when the host observes a change that warrants a planning decision, such as work accumulating at one Participant, a wait the team cannot resolve, repeated failures or the loss of an executable route. Individual steps and elapsed time alone do not trigger a review.

The host reports progress and reasons for waiting by Participant, the distribution of unfinished work, queue progress, time and Budget spent, failures, retries and the outcomes of earlier changes. The Conductor decides whether a different structure would help. Nine Participants waiting on a tenth may be exactly what the final integration step requires.

Compare the remaining time, quality and risk of continuing with the expected outcome after migration. Include the cost of handoffs, extra inference, repeated work and obtaining capacity. Mark unknowns explicitly. A qualitative comparison is sufficient when measurements are unavailable. The host enforces the [actual Budget](../0143-the-only-brakes-on-agents-are-authority-consent-budgets-and-peoples-approvals.md) and resource constraints.

Each new proposal must explain what changed. The host refuses a new attempt to repeat the same reorganization based on the same observations. Retrieving the outcome of an earlier submission is safe. A new failure or new evidence can justify an immediate change. A fixed cooldown would delay recovery, while a count limit would penalize long Tasks even as the evidence changed.

For a throughput problem, first let the host scale the [Work Queue](0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md). Only a person can set the protective concurrency ceiling. The Conductor can change the division of work, choose different Agents, add a reviewer or integrator, and add, combine or retire queues.

### Who can authorize a change

Each Root Task has a Topology Migration mode.

| Mode                | Decision                                                               |
| ------------------- | ---------------------------------------------------------------------- |
| Automatic (default) | The Conductor can proceed when the applicable approvals are in place.  |
| Approval Required   | A person must approve each migration plan.                             |
| Fixed               | Keep the current structure until a person explicitly permits a change. |

Always obtain the approvals required for the proposed change, including any new permission needed to disclose information to a successor. Irreversibly discarding unfinished output or changing a condition a person explicitly fixed also requires human approval. A reassignment or split that preserves the work within existing authority needs no additional approval in Automatic mode. Human stop commands and revocations take precedence in every mode.

An [as-written Playbook](0205-playbooks-replace-saved-topologies-and-are-input-to-the-conductor.md) keeps its existing takeover conditions. A Task failure, Topology Request or human follow-up can open that decision. An efficiency gain alone lets the Conductor suggest a change to a person. Once an authorized departure takes effect, the run proceeds in Adapted mode.

### Mapping work across teams

A migration can change Participants and routes within one Task. It can also split or combine Tasks and redistribute work between them through a corresponding [Task Plan](0177-tasks-choose-their-own-topologies-and-declare-dependencies.md) change.

The Conductor can split the work of the Root Task Thread's own team among several Tasks or bring those Tasks' work back into that team. The two forms of execution remain mutually exclusive. The host confirms that the outgoing team or Tasks have stopped before starting work on the other side.

Each mapping names a set of source pieces and a set of destinations. The Conductor describes the scope of each destination. The host derives a split, a combination or a redistribution from the relationship between the two sets. Continuing work and explicitly ending work are distinct decisions.

The host assigns each piece an ID independent of its holder. Continuing a piece or changing only its holder preserves the ID. Splitting, combining or redistributing work gives every resulting piece a new ID. The host records the source IDs and reason for each change and keeps the history of pieces that end.

For example, the Conductor can divide the original writing assignment among B (chapters 1–3), C (4–6) and D (7–9). B receives the completed versions of chapters 1 and 2 and the draft of chapter 3. The three new assignments all trace back to the original one.

### Selecting work and checking coverage

Name only the changes. The Conductor can list pieces individually or select them by a condition. In a queue of 10,000 items, a plan can move 100 and leave the rest with their existing assignments. If the proposed structure would strand any omitted work, the host identifies that work and refuses the plan.

At validation the host resolves each condition to specific work IDs and records them with the plan. Rechecks and retries use that same set. Later arrivals follow the ordinary dispatch rules. If a selected piece changes, the host rechecks the affected decisions before commit.

Use structured selectors for identifiable units such as page ranges, files and Work Queue Item IDs. Within a piece being divided, account for its entire scope, including work already completed. Suppose pages 1–30 of a 100-page document are complete. Assigning pages 31–50, 51–75 and 70–95 repeats pages 70–75 and leaves pages 96–100 uncovered. The host reports both problems. Assigning 76–100 to the third reader resolves both.

The host rejects undeclared overlap in structured assignments. For intentional overlap, such as two independent readings of the same page, the Conductor explains why both are needed and how the team will use the results.

Some divisions depend on meaning. For example, technical feasibility and business viability may both depend on the same cost estimate. The Conductor describes each scope in words, explains how the assignments cover the original request and judges their adequacy. It can add a separate verification Task when independent review is warranted. A structural check alone cannot establish semantic coverage.

### Completion, combination and retirement

All three writers must finish before the original assignment can be complete. The original evaluator still checks the original completion criteria. Nine finished chapters might contradict one another. The Conductor can assign someone to integrate them before that check.

When work is combined, retain each source's completion criteria and track their satisfaction separately. One report can meet both a market research assignment and a competitor analysis assignment. Evidence of market growth alone leaves the competitor comparison outstanding.

The Conductor can explicitly retire obsolete work with a recorded reason. Retirement never counts as completion. Resolve all affected dependencies in the same change. Retiring work cannot waive a mandatory condition or weaken the Goal. The approval rule for irreversible loss still applies.

### Dependencies across Task changes

Resolve a confirmed dependency from its historical record even if the producing Task has left the active plan. Keep the original producer, result, confirming party and exact version. If B used A's version 1, retiring A and publishing version 2 from C leaves B's record intact. The Conductor decides whether a new version warrants further work. Access checks still apply.

For an unconfirmed result, the Conductor must specify what the consumer will wait for after migration. When A splits into A1 and A2, the consumer might need A1 alone, both results or a separate integrator's result. Removing a dependency requires a reason. The host rejects missing producers for open waits, missing confirming parties and circular waits.

Keep the [Task Plan rules for started Tasks](0177-tasks-choose-their-own-topologies-and-declare-dependencies.md). A migration cannot rewrite a started Task's promised deliverable, completion criteria or input versions. If these must change, the migration commits the decision to replace the Task. The host then stops the Task and confirms termination before admitting the successor. The successor can inherit work in progress while the earlier Task retains its purpose and record.

### Coexisting revisions

For each affected piece, the Conductor can let it finish under its earlier revision, move it to the new revision or end it explicitly. This allows a team to change without restarting everyone or waiting for every earlier assignment to finish.

The default for [Work Queue Items](https://github.com/kent8192/aidash/blob/76e92c46fd5c178edbc84d95a2c1f0c807c27871/docs/adr/0209-each-work-queue-item-runs-its-own-internal-topology.md#topology-changes) remains the rule in ADR 0209. Running items, including retries, keep their starting revision. Pending and new items start under the current revision. A migration can explicitly move work that would otherwise stay on its starting revision. Earlier Participants and Threads remain available while work still depends on them. Cancellation and revoked authority take precedence.

### What a successor receives

The same Agent continuing in the same Run keeps its context. When work changes hands, the Conductor names the recipients and the information each needs. The outgoing Agent explains its decisions, progress, concerns and next steps. The host supplies the recorded output versions, outstanding Asks, operations in progress and relevant work history from the [Subnode Journal](0197-subnode-journal.md) and related records. If the outgoing Agent cannot respond, the host can still provide the recorded facts.

Recipients can refer to exact versions of completed outputs, selected conversation excerpts, evidence for decisions and unfinished files. The handoff lists unresolved issues. The host [checks each recipient's access](../0189-check-conducted-read-dependencies-before-handoff.md). Agent Memory does not move automatically. Each successor uses its [own Bindings](../0192-conducted-agents-use-their-own-bindings.md), Secrets and authority.

When a split gives several Tasks access to unfinished files, they share a read-only snapshot of the source Task Layer. Each sees only the files it may read and writes into its own Task Layer. The ordinary [Fold and conflict rules](0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md) apply. A [restart of a single Participant](0194-a-restarted-participant-continues-in-its-old-task-layer.md) can still transfer its existing layer to a single replacement.

### Replies and acceptance

An outstanding Ask keeps its ID. The migration can name one or more authorized recipients for the reply. In the example, the reviewer answers the original question about chapter 3 once, and B receives the answer. If the reviewer has already answered, the handoff can reference that answer without asking again.

Delivery and acceptance remain separate under [ADR 0212](https://github.com/kent8192/aidash/blob/d6442c4e17658e03930a9774728d8af291f62674/docs/adr/0212-verifying-an-answered-ask-after-delivery.md). A previous recipient's acceptance remains attributable to that recipient. It cannot stand in for a new recipient's decision.

When a Human Request asks a person for information, transfer the question with the work. At commit, redirect any pending reply to the authorized successor before ending the earlier Run. Preserve the question's ID and history. If the person has already answered, including during preparation, let the successor read that answer subject to access checks. This amends [ADR 0074](../0074-mcp-sampling-and-elicitation-wait-inside-the-open-tool-call-and-a-sampling-completion-is-an-inference-attempt-of-the-run.md) only for transferred questions. Other pending Human Requests still close when their Run ends.

A [Tool call approval](../0075-tool-call-approvals-join-capability-approvals-and-every-approval-resumes-the-exact-call.md) resumes only the original call. Run grants stay with that Run. A successor obtains any approvals its own actions require.

### Recovering a shared Work Queue Participant

If a [Collector ends before receiving a result](https://github.com/kent8192/aidash/issues/1588), keep the Item's judgment and Fold. Release its processing slot. The wave can report the outcome when its Items reach terminal states. Other waves and queues can proceed. Keep the Card open while delivery or required acceptance is outstanding.

Store the notice, delivery reference, pinned recipient and pending files with the Item. A local delivery requires the corresponding input in the recipient Task's Run ledger. A completion message or a `deliver` event alone cannot prove receipt. Reconcile missing inputs on restart, recheck access to the original material and deliver once. Recovery must preserve earlier judgments and Folds, including work such as OCR.

Retry temporary waits. Report a closing, missing, ended or unauthorized recipient to the Conductor. To restart a completed or failed member, the Conductor can reapply the current document at its current revision, keeping the same seat, Agent and model. A cancelled Run stays cancelled. Refuse changes that would discard a pending delivery or give it to a different principal. A new Card cannot inherit it. Stopping the queue cancels outstanding sends and preserves receipts.

If a [shared expert ends with unanswered Asks](https://github.com/kent8192/aidash/issues/1607), each dependent Item waits for its own answer. Before completion, remind the expert at most once per open request on that Run. Lease recovery alone leaves the requests intact. After completion, cancellation or terminal failure, report each open request to the Conductor with its queue, Item, seat and request ID. A final message cannot answer another Item's question. On an authorized restart, check access and redeliver only the original unanswered questions, once per replacement Run. Keep already recorded answers and let independent Items continue.

### Changes while the Conductor plans

The host determines which work must pause from the proposed mapping and the current execution state. It pauses only the affected work and any other work needed to keep the change consistent. Independent work continues.

Before applying the plan, the host rechecks the affected work against the latest state. Unrelated activity leaves the plan valid. If the writer has finished chapter 3 or received a new assignment in the meantime, the host reports the relevant differences to the Conductor. The Conductor revisits only the decisions they affect. The host cannot silently reinterpret an assignment.

### One decision per migration

All mappings in one Topology Migration take effect together. If only two of the three writers can take over, the host cannot assign them their chapters and leave the third assignment behind. The Conductor can submit independent changes as separate migrations.

The Conductor reviews structural proposals and makes planning decisions one at a time per Root Task. Once it adopts independent migrations, the host can prepare and execute them in parallel. Each must pass a fresh check before commit. The host serializes migrations whose affected work overlaps, including those that change the same Participant or Thread. The Conductor replans the later change from the earlier outcome.

### Preparing the handoff

Preparation is a reversible pause. The host blocks new operations on affected work and lets operations already under way reach a safe handoff point. It saves the state and prevents the outgoing holders from writing to the affected destinations before reporting readiness. They retain their assignments until the decision.

| Operation             | Condition for handoff                                                 |
| --------------------- | --------------------------------------------------------------------- |
| Model inference       | Record the response or interrupt it if it can be discarded safely.    |
| Read-only call        | Let it finish or interrupt it when it is safe to repeat.              |
| File write            | Wait for the write to settle before taking the snapshot.              |
| Command               | Wait for completion or confirmation that it stopped.                  |
| External change       | Establish the outcome before handing over work that depends on it.    |
| Question for a person | Preserve the question and prepare an authorized route for its answer. |
| Tool call approval    | Keep the decision tied to the original call.                          |

If the outgoing Agent becomes unresponsive, try normal recovery first. If recovery fails, show the Conductor the last good snapshot, recorded history, unresolved operations and work at risk. The Conductor decides whether to wait, resume or reassign. A successor that could write to the same destination must wait until the former writer can no longer change it. This includes confirmation from a delegated Node when its work must stop.

### External changes across Runs

Suppose the writer sent the manuscript to a publisher and lost the response. [Stopping the Run](../0112-egress-does-not-hold-the-run-lock-and-an-in-flight-request-notices-a-stop-within-5-seconds.md) cannot establish whether the publisher received it. The history of that operation follows the work across Runs. A new assignment or Run ID alone never justifies another send.

Preserve successful outcomes without repeating the change. For an [Uncertain Call](../0106-tool-calls-are-failed-or-uncertain-and-an-idempotent-declaration-makes-a-call-replay-safe.md), follow the existing replay policy. A replay-safe retry uses the same idempotency key. Otherwise a person must reconcile the outcome. An Unrecorded Call from an ended Run remains closed to replay and reconciliation. Carry forward the warning that the change may have happened in part so the successor cannot automatically repeat it.

Only work that depends on resolving an external outcome must wait. Unrelated work can migrate in a separate plan. The host cannot drop the blocked mapping from a plan it has already received.

### Commit and recovery

Each Topology Migration has a unique ID. Submitting the same ID and plan again returns the recorded outcome or resumes an interrupted migration from its recorded state. Refuse different content under that ID. A revised plan gets a new ID linked to the earlier plan. Use the [Subnode Journal's duplicate detection](0197-subnode-journal.md) to recover without creating a second Task, Run, file or delivery for a step that already succeeded.

| State      | What happens next                                                                                                   |
| ---------- | ------------------------------------------------------------------------------------------------------------------- |
| Proposed   | The host validates the plan. A rejected plan leaves the earlier assignments in effect.                              |
| Validated  | The host identifies the affected work and starts preparation.                                                       |
| Preparing  | The host gathers the handoffs and waits for the operations above to settle.                                         |
| Ready      | Recheck the premises and record one decision for the whole plan.                                                    |
| Aborted    | Preparation failed or a premise changed before commit. Release the preparations and resume earlier work where safe. |
| Committed  | The mappings are binding. Confirm required stops, deliver the handoffs and start the successors.                    |
| Recovering | If a stop, delivery or startup fails after commit, retry the missing step under the new assignments.                |
| Completed  | The handoffs are complete. The assigned work can still be running.                                                  |

On one Node the host records the decision and all assignment changes in one transaction. Only a commit authorizes the migration to terminate outgoing Runs. Runs that still serve other assignments continue with those assignments. On abort, lift the pause where safe. If an earlier Run cannot resume, restore its saved state in a replacement Run under the earlier Topology or ask the Conductor to reconsider. Human stops and revocations still apply.

When a failure obscures the commit outcome, recover from the recorded decision. After commit a successor may already have written files or changed an external service. Returning to an earlier structure then requires another migration.

### A migration involving several Nodes

Each Node decides whether it can prepare its part under its own authority, consent and cost rules. It records its preparation and reports readiness to the requesting Node. The requesting Node durably records a single commit or abort decision for the migration. Commit requires every affected Node to be ready and the final checks to pass. A refusal requires an abort.

Each Node follows that same decision, including after a connection failure. A prepared Node that cannot learn the outcome keeps conflicting work paused until it can retrieve the decision. A timeout alone cannot authorize either side to start. A commit never overrides a local stop or revocation.

### Waits and limits across revisions

Check the earlier and proposed revisions together. Include outstanding Asks, return routes for passed work, joins, Task Dependencies, Work Queue waits and waits introduced by the migration. Refuse a plan that creates an unavoidable circular wait and report the path to the Conductor. For example, A might be waiting for B's answer while B's proposed successor needs A's output to answer. Neither revision alone shows that cycle.

Back Pass rounds and retry counts follow the work. If a writer has used eight of ten review rounds, a replacement has two left. Each piece after a split inherits the rounds and attempts already used. When several pieces combine under the same limit, use the smallest remaining allowance. Reorganization never resets the requester's Budget.

### Retiring an earlier revision

Keep the parts still needed by running work, outstanding Asks, undelivered results, unfinished Work Queue Items, files or snapshots in transit and operations awaiting confirmation of a stop. Release execution resources as their last dependency ends. Keep the Topology definitions and migration history in the Subnode Journal so Graph View can replay the transition.

### Graph View and human edits

Show all active revisions, including earlier ones still serving work. Compare Participants and Threads before and after a change, marking additions, removals and continuations. Draw the mappings so a person can follow a split, combination or reassignment. Selecting a piece traces it from the original request to its current holder.

Show preparation, pending stops, handoffs and the reason for any failure. Replay shows the structure at a selected time, why it changed and how the migration turned out.

A person can edit both the destination Topology and the mappings in Graph View. For example, they can drag the chapter 3 assignment to B. The Conductor supplies missing handoff details and submits the plan for host validation. It must preserve the person's explicit assignments. If a mapping cannot be applied, explain the conflict to the person before changing it.

Approval covers only what the person reviewed and confirmed. If the Conductor adds a permission, a disclosure or an irreversible discard, obtain separate approval for that addition. In Approval Required mode, show the complete plan with the Conductor's additions for approval before commit.
