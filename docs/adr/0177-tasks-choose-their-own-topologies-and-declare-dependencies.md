# Each Task can have its own Topology and declare what it waits for

A large Root Task can include work that benefits from different teams. This amends the one-Subnode-per-Root-Task decision in ADR 0175. The Conductor can split out a Task at any depth when it has its own deliverable and completion criteria, and choose a Topology for that Task. Participants can divide work within the existing Topology.

One Conductor serves the Root Task and chooses a separate Topology for each Task that needs a team. Each team can propose a change to its own Topology.

The Conductor adds a Task Dependency only when the downstream Task needs something from the upstream Task. For a deliverable, the Conductor specifies the producing Task, the expected output and who confirms the version to hand over. That can be an Exit Point or the Conductor itself. The host starts the downstream Task when its prerequisites are satisfied. This lets verification take the exact archive selected for delivery even while the producer continues other work.

Participants can propose changes as work proceeds. The Root Task's Conductor confirms related changes to Tasks and their dependencies together. For example, adding a Task to produce a source ledger and making verification depend on that ledger take effect as one change.

Each Root Task admits one structural proposal for review at a time, in arrival order. Its Conductor decides whether to adopt it. While a proposal is under review, the host rejects later structural proposals and identifies the proposal under review. The Graph View retains the rejected submission as a draft. Adoption, rejection or withdrawal reopens admission. An interrupted review must be recoverable so that it cannot close admission indefinitely. Task execution, result delivery and stop commands continue during review.

A required result can also be a decision, such as approval to publish. Each dependency names the result that justifies the wait. If the producer ends without supplying it, the host identifies the missing result and the affected dependency to the Conductor. The Conductor can retry, choose another source or revise the receiving Task. Independent Tasks continue.

When an input changes after work has started, the Conductor judges which existing results still satisfy the completion criteria and which work should continue, change or run again. The record identifies the version each result actually used so that the Conductor can make that judgment.

The Conductor may remove an obsolete Task from the active plan, recording why and resolving each dependency on it in the same change. The Task and its past work remain in the history. Root Task completion is judged against the current plan and Goal.

To stop work, the Conductor issues a command carrying the Task ID and the reason. The Task's Thread displays the command. The host prevents new work on that Task and lets work in progress reach a safe stopping point. The Graph View shows when a stop has been requested and when execution has actually stopped. A late result stays with its original Task and requires an explicit decision by the Conductor before reuse elsewhere.

Stopping a parent Task also stops its active descendants. In the same plan change, the Conductor can move a descendant that another branch still needs to a surviving parent. The moved Task keeps its ID, work history and dependencies. Stop commands go to the active Tasks remaining in the stopped subtree, each with the reason. For example, stopping work on one report can leave its source ledger running under a common parent when a second report depends on that ledger.

The host rejects a proposed dependency cycle before the change takes effect. If actual waits deadlock during execution, the host identifies the Tasks and conditions that keep each other waiting and wakes the Conductor to revise the plan. Waiting for a person or an external process can take time. Elapsed time alone does not establish a deadlock.

In the Graph View, each Task appears as a rectangle with rounded corners and a dotted outline. Inside the rectangle the view draws that Task's Participants and the Threads of its Topology. A dependency arrow points from the supplying region to the receiving region and names the required result. Selecting it shows the wait condition, its current state, who confirms it and, when applicable, the confirmed version.

The initial view shows the Root Task's immediate children. Expanding a Task reveals its children as nested regions. External dependencies of hidden descendants meet the collapsed region as a group. Expanding it reveals the actual endpoints.

Sibling Task regions occupy separate space. The layout routes dependency arrows around unrelated Task regions and clears agent nodes and labels. A dependency that spans nesting levels can cross the enclosing boundaries needed to reach its endpoints. The layout reserves room for arrowheads and labels and recomputes routes when Tasks change or regions expand or collapse.

Live updates preserve the selection and viewport while the selected Task remains visible. The layout moves affected neighbours first and expands the surrounding space when needed to keep regions and routes clear.

A person can propose adding or splitting Tasks and adding or removing dependencies from the Graph View. Drawing a dependency prompts for the required result. The view distinguishes proposed changes from the active plan until the Root Task's Conductor confirms them.
