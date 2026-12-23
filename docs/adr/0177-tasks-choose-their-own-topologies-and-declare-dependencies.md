# Each Task can have its own Topology and declare what it waits for

[ADR 0216](0216-return-held-work-before-failing-a-team.md) amends how the host handles a Participant that ends while holding work.

[ADR 0260](0260-applied-topology-carries-confirmed-plan-inputs-and-queued-revocations-hold.md) records confirmed plan inputs on each Subnode's `AppliedTopology` and governs queued Entry Point admission and revocation holds.

A large Root Task can include work that benefits from different teams. This amends the one-Subnode-per-Root-Task decision in ADR 0175. The Conductor can split out a Task at any depth when it has its own deliverable and completion criteria, and choose a Topology for that Task. Participants can divide work within the existing Topology.

One Conductor serves the Root Task and chooses a separate Topology for each Task that needs a team. Each team can propose a change to its own Topology.

At each planning decision the Conductor commits the next executable group of Tasks using the results available at that time. A group can contain one Task or several independent Tasks. The Conductor commits changes together using Append, Edit and Replace. Decisions that require future observations are made when those observations arrive. This bounds the work that a mistaken early assumption can start, at the cost of more planning calls when later work is predictable.

A Task is eligible to enter the plan once its starting inputs, exact required versions and approvals are available and the receiver can read the inputs. The host handles waits for execution capacity after the Task enters the plan. The Conductor adds a Task Dependency only when the downstream Task needs a result from the upstream Task. For a deliverable, it names the producing Task, the expected output and who confirms the version to hand over. That can be an Exit Point or the Conductor itself. This lets verification take the exact archive selected for delivery even while the producer continues other work.

For a Node Entry Point, the requester approves the destination and the exact message versions before dispatch. The grant records each source message and its attachment IDs and digests. The receiving Node hands those references to its Entry Points. They can read the pinned records through the live grant and copy the original bytes into the receiving Task Layer. An onward Node grant needs its own approved inputs.

Participants can propose changes as work proceeds. The Root Task's Conductor confirms related changes to Tasks and their dependencies together. For example, after a source ledger version is confirmed, adding its verification Task and linking it to that exact version take effect as one change.

Each Root Task admits one structural proposal for review at a time, in arrival order. Its Conductor decides whether to adopt it. While a proposal is under review, the host rejects later structural proposals and identifies the proposal under review. The Graph View retains the rejected submission as a draft. Adoption, rejection or withdrawal reopens admission. An interrupted review must be recoverable so that it cannot close admission indefinitely. Task execution, result delivery and stop commands continue during review.

The host checks the plan revision and the input versions, readability and approvals required by the proposed change before committing it as a whole. A changed prerequisite that makes a Task ineligible rejects the whole change with the affected Task and reason. The Conductor can resubmit the eligible Tasks. Independent Tasks continue under their own checks. Observations outside the proposed change leave its validity to the checks on its own prerequisites.

The host wakes the Conductor when a confirmed result makes another Task decision possible, even while other Tasks from the same group are still running. Failures, input version changes and revoked approvals can also trigger a decision. The host combines notifications that arrive together and runs one planning decision per Root Task at a time.

When the next planning decision requires an external observation over time, reuse a suitable authorized Duty or create one under the existing Duty authority and approval rules. A webhook trigger can receive the observation, or a Watcher can collect it from the external service. The Task Plan records the condition that would make another decision possible and shows it in Graph View. An observation wakes each waiting Root Task whose condition matches and that may read the result. Work delivery uses the existing single-recipient Duty booking. A delivered event supplies evidence for the next decision under [ADR 0142](0142-a-duty-acts-only-for-its-requester-and-an-event-is-input-never-a-requester.md). The host applies the receiving Task's own starting checks to any proposed work. Internal Task results reach the Conductor through Task result delivery.

When a new Duty is needed, the Conductor adds a Task to set up the observation and chooses its Topology. The assigned Agent creates the Duty under the requester's authority. The setup Task names the condition and any exact event-payload field matches in `duty_observation`. The host registers the waiting Root Task when a Webhook trigger or Watcher is enabled on the Duty created by the assigned Agent. Missing input or permission that requires a person follows the existing human request and approval flow.

The host removes the wait registration when it is resolved or the waiting Task ends. A Duty created for this purpose stops once its last dependent wait ends and keeps its settings and history. An existing standing Duty continues under its own lifecycle.

A required result can also be a decision, such as approval to publish. Each dependency names the result that justifies the wait. If the producer ends without supplying it, the host identifies the missing result and the affected dependency to the Conductor. The Conductor can retry, choose another source or revise the receiving Task. Independent Tasks continue.

When an input changes after work has started, the Conductor judges which existing results still satisfy the completion criteria and which work should continue, change or run again. The record identifies the version each result actually used so that the Conductor can make that judgment.

The Conductor may remove an obsolete Task from the active plan, recording why and resolving each dependency on it in the same change. The Task and its past work remain in the history. Root Task completion is judged against the current plan and Goal.

To stop work, the Conductor issues a command carrying the Task ID and the reason. The Task's Thread displays the command. The host prevents new work on that Task and lets work in progress reach a safe stopping point. For a Node handoff, the host records the stop request and waits for the receiving Node to confirm termination before admitting a replacement. The Graph View shows when a stop has been requested and when execution has actually stopped. A late result stays with its original Task and requires an explicit decision by the Conductor before reuse elsewhere.

An Edit that changes the expected deliverable or its input version applies before the Task starts. To replace a running Task, the Conductor uses the stop procedure. A successor that can affect the same destination enters the plan after the host confirms the stop.

A stop reaches everything the Task's team started: its members' Runs, its Work Queue items and its Nodes. Its Work Queues close, so nothing new is dispatched; pending and running items read cancelled while completed items and their results stay. A seat still awaiting generation gets no Run, and its pending request is withdrawn. The Task reads stopped only after every Run it started has ended, its queue items' included, so a successor finds the Task Pods and Task Layers they held released. No separate stop deadline applies: a Run whose Runner is gone ends through Lease Recovery, and while the Task is stopping the plan names the Runs it still waits for (#1408).

Work runs either in the Task Plan or in the Root Task Thread's own team, never in both. While a team applied to that Thread still runs, the host refuses to start Task Plan work; the Conductor stops that team with `team_stop`, which uses the same stop, or moves its work into the plan. While the plan has active Tasks, the host refuses to apply a team to the Thread or hand it work (#1408).

Stopping a parent Task also stops its active descendants. In the same plan change, the Conductor can move a descendant that another branch still needs to a surviving parent. The moved Task keeps its ID, work history and dependencies. Stop commands go to the active Tasks remaining in the stopped subtree, each with the reason. For example, stopping work on one report can leave its source ledger running under a common parent when a second report depends on that ledger.

The host rejects a proposed dependency cycle before the change takes effect. If actual waits deadlock during execution, the host identifies the Tasks and conditions that keep each other waiting and wakes the Conductor to revise the plan. Waiting for a person or an external process can take time. Elapsed time alone does not establish a deadlock.

In the Graph View, each Task appears as a rectangle with rounded corners and a dotted outline. Inside the rectangle the view draws that Task's Participants and the Threads of its Topology. A dependency arrow points from the supplying region to the receiving region and names the required result. Selecting it shows the wait condition, its current state, who confirms it and, when applicable, the confirmed version.

The initial view shows the Root Task's immediate children. Expanding a Task reveals its children as nested regions. External dependencies of hidden descendants meet the collapsed region as a group. Expanding it reveals the actual endpoints.

Sibling Task regions occupy separate space. The layout routes dependency arrows around unrelated Task regions and clears agent nodes and labels. A dependency that spans nesting levels can cross the enclosing boundaries needed to reach its endpoints. The layout reserves room for arrowheads and labels and recomputes routes when Tasks change or regions expand or collapse.

Live updates preserve the selection and viewport while the selected Task remains visible. The layout moves affected neighbours first and expands the surrounding space when needed to keep regions and routes clear.

A person can propose adding or splitting Tasks and adding or removing dependencies from the Graph View. Drawing a dependency prompts for the required result. The active plan shows committed Tasks. Changes proposed by people and Participants remain visible as drafts while their starting prerequisites are unresolved. The Root Task's Conductor can adopt a draft when the affected next Tasks become eligible.

## Conductor prompt evaluation

Use DSPy to compare candidates with the effective Conductor prompt before adopting a change. Measure stability across repeated runs of the same input, adequacy of Task boundaries, dependencies and Topologies, and validity against the host's structural checks. Measure diversity by reporting adequacy and validity across varied small, medium and large requests. Evaluate next-step planning on sequences of observations and plan changes as well as initial proposals.

When candidates have different strengths, combine the instructions that produced those strengths and evaluate the combined candidate against the originals under the same model settings. Iterate using the training and validation cases. Use separate held-out cases to verify the final candidate across all four measures before adopting it.
