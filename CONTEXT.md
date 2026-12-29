# Aidash

People and Agents work together on a Task in one Workspace. Agents choose
their own contributions, share results and submit an answer for independent
judgment against the same Goal.

## Language

### Workspaces and people

**Identity** is Aidash's record of a person across sign-ins. One Identity
can belong to several independent Workspaces.

**Workspace** is the boundary for access, Tasks, files, Memory, Connections
and spending. Its kind is either `Personal` or `Shared` and stays fixed.

**Personal Workspace** is the private Workspace Aidash creates at first
sign-in. Its Owner is its only user and cannot invite anyone or transfer it.

**Shared Workspace** is a Workspace someone creates for collaboration.
Everyone in it can read all its Tasks and Artifacts, including those from
before they joined.

**Owner** is the one person who manages membership, Connections, credentials,
spending limits, Dreaming and deletion for a Workspace. The Owner of a Shared
Workspace can transfer ownership to a Member.

**Member** is a person who joins a Shared Workspace by invitation. Both
Members and the Owner can start Tasks, work with files and use Agents and
Skills.

**Invitation** is an offer to join a Shared Workspace. Both the Owner
sending it and the person accepting it must acknowledge that joining
exposes the entire Task and Artifact history.

**Requester** is the person asking for work, directly or through a Duty.
Only the Requester can agree to a change of Goal.

### Shared Tasks and participation

**Task** is one request with one Goal, one outcome and limits shared by
all its Runs. Work begins immediately with three Participants by default,
or any permitted number the Requester chooses, including one.

**Goal** is the whole result the Task must achieve. The initial request
sets revision 1.

**Goal revision** is an immutable statement of the Goal. When the
Requester agrees to a substantive change, the new revision invalidates
pending and queued submissions for earlier revisions.

**Agent** is a versioned definition of instructions, model and available
capabilities. Several Runs can use the same Agent version at once.

**Run** (`TaskRun`) is one durable execution of an Agent version with its
own conversation and Scratch Space. A Run has one role, chosen from
`Participant`, `GoalJudge` and `Dreaming`.

**Participant** is a Run that chooses work, asks for help, shares findings
and can submit a result. Participants are equal peers with no power to
assign work to one another or declare success.

**Task-local Agent** is a specialist a Participant creates using resources
already available to the Task. It gains no extra access, Budget or Slot,
and reuse in another Task requires a person to save its definition.

**External Agent** is a peer participating through the Agent Client
Protocol (ACP) under the same access, publication and spending rules.

**Help request** is a request for another Participant. Aidash combines
duplicates and checks Task concurrency, remaining Budget and available
Slots before admitting a Run.

**Retirement** ends one Participant's Run and releases its Work Claims.
Its published work, costs and outstanding external actions stay with the
Task.

**Review round** gives fresh Participants a chance to find missed work
after everyone retires and any pending judgment finishes. If the Goal
remains unmet at the Task's review limit, Aidash asks the Requester how
to proceed.

### Messages, files and claims

**Message** is one entry in a Task's conversation, written by a person,
a Run or Aidash. It can reply to another Message and refer to specific
Artifact versions or a Work Claim.

**Board** is a projection of selected Messages showing current Work Claim
status and referenced Artifact versions. Conversation and Board share
the same replies, search results and unread history.

**Announcement** is a Board Message describing intended work. Several
Participants can explore the same question without reserving anything.

**Workspace file** is a shared input or reference with immutable versions.
A version identifies the exact input that a Run used.

**Scratch Space** is a Run's private working storage, created for that Run
and reclaimed when it ends. Only the same Run can resume from its newest
verified checkpoint, with any gap since the checkpoint visible.

**Artifact** is a result a Run explicitly publishes to the Task. Each
version is immutable and remains usable by peers after its author retires,
unless withdrawn.

**Work Claim** (`WorkClaim`) is a Run's exclusive lease on a resource
identified by Task, resource kind, key and input version. It lasts five
minutes, with a hard cap of 30 minutes from the initial grant even across
restarts.

**Claim renewal** extends a live lease to five minutes from renewal or
the hard cap, whichever comes first. It requires new, verifiable progress
on that work, such as a distinct intermediate Artifact, a new test result
or an advance in processed units, and the same evidence counts only once.

**Claim generation** identifies one grant of a Work Claim. Only the
current holder can commit a result, before expiry and with matching
claim and execution generations.

**Claim expiry** makes the resource immediately available without waiting
for cleanup. A waiting peer has priority over the previous holder.

**Handover** shares enough published work for a peer to continue without
access to the previous Run's Scratch Space. For long work, the holder
publishes completed units as Artifacts with the input version and completed
range before the lease ends, so the next Run can resume at the first
unpublished unit.

### Submission and judgment

**Completion Candidate** (`CompletionCandidate`) is a Participant's proposed
answer for one Goal revision with the exact Artifact versions to assess.
Publishing another draft leaves the submission unchanged.

**Pending judgment** applies to at most one candidate per Task. Identical
submissions coalesce, and a peer's different submission waits in the queue
without interrupting the current judgment.

**Replacement submission** lets only the Run that submitted the pending
candidate replace it. An atomic compare-and-swap checks the exact active
candidate ID and Goal revision and returns the current candidate on a
stale edit.

**Goal judge** (`GoalJudge`) is an independent Run that examines the
submitted work in isolation against the whole Goal. It can investigate
and report defects but cannot repair work, replace the submission or
assign a correction.

**Judgment attempt** is one assessment counted at its start, even if
the verdict is later discarded. A retry of the same model dispatch
stays within the attempt, and recovery preserves the count and charges.

**Judgment limit** is the finite cap on attempts set when the Task starts.
At the cap, Aidash lets the active judgment finish, then releases the Slot
and asks the Requester how to proceed if further judgment is needed.

**Judge defect** is a Board Message identifying an unmet condition, the
affected Artifact or answer, steps to reproduce the problem and a concrete
correction. Peers choose how to address it while the next eligible queued
candidate advances.

**Human decision** supplies missing information or a choice the judge
cannot infer. A preference requested by the Goal establishes only that
choice, and a person's acceptance of an output cannot establish completion.

**Deliverable** is the answer and exact Artifact versions adopted once
the judge finds the whole Goal met. Aidash rechecks the pending candidate
and current Goal revision atomically before completing the Task and winding
down the remaining Runs.

### Connections and external actions

**Workspace Connection** is the access an Owner configures to a particular
account, set of destinations and permitted operations. Using a Connection
reveals no credentials to the caller.

**ChatGPT Plan Connection** lets a person use their own plan only in their
Personal Workspace. A Shared Workspace never falls back to a person's plan.

**Workspace secret** is a write-only credential restricted to named hosts
in one Workspace. Deleting the Workspace purges its secrets.

**Egress gateway** mediates outbound traffic, attaches credentials and
meters usage. Revocation cuts off active connections as well as new calls.

**Known read** is an in-scope operation known to make no external change
or new disclosure of private data. A tool's read-only declaration requires
a matching verified schema digest and cannot grant access.

**Exact-call consent** is the Requester's or Owner's permission for a
change, new private disclosure or uncertain effect within a Connection's
scope. It binds the Connection, destination, operation, target and exact
arguments, so a change requires new consent.

**External Operation** (`ExternalOperation`) is the single record all Runs
and retries share for one intended action. Before dispatch, Aidash reserves
it by Workspace, Task, initiating request or Duty event, Connection,
operation and target.

**Payload conflict** occurs when peers propose different arguments for
the same action and requires a decision before sending. An intentional
repeat needs a distinct request, even for identical arguments.

**Dispatch right** lets one Run send the reserved arguments. At dispatch,
Aidash rechecks access, consent, execution authority and any applicable
Work Claim, even after a takeover.

**Unknown outcome** (`DispatchedOutcomeUnknown`) means an external action
may have occurred. Only dependent work waits, and the Requester or Owner
can stop that work or supply a verifiable external receipt for this
operation.

**External receipt** is the only evidence that can resolve an unknown
outcome for the exact dispatch. A retry requires a receipt establishing
`DefinitelyNotSent` and fresh authority and consent checks.

**Non-delivery report** records a person's observation about one operation.
The outcome stays unknown, the cost reservation stays open and no resend
is authorized.

### Workspace Memory

**Workspace Memory** holds reusable notes available only within one
Workspace. Learned, manually written and edited notes have equal standing
as suggestions and cannot change a Goal, grant access or authorize a call.

**Memory Lookup** (`memory_lookup`) is the only way an Agent retrieves notes.
It rechecks Workspace access and excludes deleted notes on every read,
and no titles, note contents or index summaries appear automatically at
Run startup or recovery.

**Source item** is the exact shared item and version a note depends on.
Withdrawing it immediately hides the note, even in cached results.

**Memory note** is an editable suggestion that can stand alone when a
person writes it without a source. Notes from items that can be withdrawn
separately stay separate.

**Dreaming** is a background Run that extracts and organizes notes after
a Task ends. It starts enabled in a Personal Workspace and stays off in
a Shared Workspace until its Owner opts in.

**Memory edit** is a person's change to or deletion of a note. Dreaming
rechecks the revision, deletion and source availability before saving,
so late results cannot undo edits or restore deleted notes.

### Skills and Plugins

**Marketplace** distributes versioned packages, including Plugins.
Acquiring a package leaves Workspace access and spending limits unchanged.

**Skill** is a set of instructions and supporting material for a kind of
work. A Skill can stand alone or belong to a Plugin.

**Plugin** packages Skills and Model Context Protocol (MCP) servers.
An Agent version pins the Plugin and its dependencies to exact versions.

**Plugin source** identifies a Marketplace release, a directory at a
GitHub commit or a specific Artifact version in this Workspace. All three
undergo the same package checks.

**Isolated Plugin test** loads the pinned package without publishing it
externally, checks required Skills, connects to local or remote MCP servers
and invokes the required tools. Skipping a required component fails the
workflow check.

**Plugin enablement** is a person's explicit decision to save and enable
the Plugin for use by other Runs. Passing a test or Goal judgment grants
no access.

**Plugin data** is private to the Run and Plugin by default. Opt-in
persistence keeps versions per Workspace, Agent and Plugin, and a save
against a stale version reports a conflict.

### Capability exposure

**Binding snapshot** records the exact capabilities and restrictions
selected for a Run. Current access still governs each use.

**Exposure policy** determines which bound capabilities and Skill bodies
a model request carries.

**Discoverable capability** is a bound capability the Run may currently
find and describe.

**Pinned Skill** is the fixed copy of a Skill a Run uses throughout its
execution.

**Exposure set** contains the capability definitions and Skill bodies
present in one model request.

**Load** brings a discoverable capability into later requests without
changing access or the Binding snapshot.

**Mandatory exposure** covers capabilities the Run must have available in
every model request, including the means to find, describe and load tools.

**Eager binding** places a capability in the Exposure set from the first
request without increasing the Run's authority.

### Collections and scripts

**Collection** is a named set of structured Records in one Workspace.
Collection Rules constrain writes, for example by requiring unique values.

**Record** is a Collection entry with a stable identity and immutable
versions. An edit must name the expected version, and retrying an accepted
write does not create another version.

**Script tool** is a versioned program that can run independently or serve
an Agent or a Duty.

**Script SDK** exposes a limited set of Workspace operations to scripts,
subject to current access and Connection checks.

**Live preview** is a person's view of a web server a Run starts in an
isolated environment.

### Duties and Notices

**Duty** specifies a trigger, Goal, input and execution limits for work
the Requester reviews and enables. The Owner can stop it, and if the
Requester leaves the Workspace, it stops until someone explicitly takes
over and resumes it.

**Duty event** is an input from a schedule, webhook, Workspace event or
poll. Aidash records each distinct event once per Duty and delivers it
once to a matching explicit wait if one exists.

**Watcher** polls a permitted Connection for Duty events without a model
call. Event data cannot change the Requester, Goal or access.

**Duty filter** runs without a model call on events that match no explicit
wait. Each eligible delivery starts one ordinary Task, and a busy Duty
keeps distinct events in order.

**Event coalescing** is an opt-in rule for state updates that retains
only the latest pending value per key for delivery while preserving the
full event history.

**Advance consent** is an Owner's time-limited permission for a recurring
Duty action on a specific Connection, destination, operation and target.
Aidash rechecks the grant and current access at execution time.

**Notice** tells a Run about questions, mentions and unread Board changes
at the next turn, separately from tool results. Stops, access loss and
Budget exhaustion take effect immediately even during a call.

### Spending and execution

**Workspace Budget** is the monthly spending allowance for work in one
Workspace. Dreaming draws on it and waits for funds or a permitted
Connection without reopening the Task.

**Task Budget** is an optional lower spending limit within the Workspace
Budget. All Participants, replacement Runs and the Goal judge draw on the
same applicable limits.

**Cost reservation** sets aside the estimated maximum before a paid
model dispatch and preserves room for judgment. A late receipt settles
actual usage once against the original attempt, even after retirement
or claim expiry.

**Worker** supplies execution capacity for steps from many Runs. Changing
the number of Workers leaves Task participation and Run identities intact.

**Slot** is one unit of Worker capacity. A Run waiting for a person,
external result or more Budget does not need a Slot.

**Execution generation** identifies a Worker's current lease to execute
a Run. Acquiring the lease advances the generation, blocking stale writes
and revoking the previous generation's Egress access.

**Recovery** resumes the same Run after interruption. Replacing an Agent
starts a new Run with its own Scratch Space.

**Worker demand** measures the Slots needed for active and actionable work.
Ready Runs and help requests, due Duty events or polls, resolved waits,
expired leases and undelivered outcomes can each wake the pool from zero.
