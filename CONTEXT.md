# Aidash

People and Agents work together on a Task in one Workspace. Agents choose
their own contributions, share results and submit an answer for independent
judgment against the same Goal.

## Language

### Tenants, Workspaces and people

**Identity** is Aidash's record of a person across sign-ins. One Identity
can belong to several Tenants.

**Tenant** is the boundary that owns a Tenant Registry and one or more
Workspaces. Its kind is either `Personal` or `Shared` and stays fixed.

**Personal Tenant** is the private Tenant Aidash creates at first sign-in
with a default Workspace. Its sole user cannot invite anyone or transfer
it, and can create multiple Workspaces inside it.

**Shared Tenant** is a Tenant created for collaboration across one or more
Workspaces.

**Tenant Registry** holds the versioned Models, Skills, Agents, Plugins,
Script tools, Connections, Tenant secrets and Custom images available to
Workspaces in that Tenant.

**Custom image** is a Tenant-provided prebuilt OCI base environment for an
Agent's work. Aidash imports and pins each version by digest, inspects it
for malware, vulnerabilities and prohibited licenses, and requires explicit
Workspace approval per digest before Runs can select it.

**Dependency policy** is the declarative rule set governing allowed package
sources, prohibited licenses, banned packages, blocked advisories, and
pre-install inspection across official images, Custom images, Agent Plugins,
runtime packages and Marketplace packages. A Deployment sets minimum rules
(optionally marked `mandatory`), Tenants may tighten them, and scoped
time-limited exceptions are audited.

**Tenant audit log** (`tenant_audit_events`) is the append-only Tenant
record of administrative decisions on dependency policies, exceptions, and
Custom images. Run-level execution facts stay in Workspace `run_activities`.

**Inbox** is a person's view of outstanding decisions and other matters
that need attention across their Tenants and Workspaces. An item leaves
the Inbox when the underlying matter is settled.

**Tenant Configurator** is the built-in conversational administration Agent
for configuring a Tenant's Registry, Workspaces and settings within the
authority of the administrator running it. Aidash picks the model that
answers. An operator's model comes first and the Tenant's own accounts follow
in a fixed order. When the one that pays fails, the next one answers only
after the person has approved it. Entering secret values or the hosts a
credential goes to, viewing webhook signing secrets and purging a Tenant or
Workspace remain direct human actions.

**Workspace** belongs to one Tenant and is the isolation boundary for
Tasks, Workspace files, Workspace Memory, Collections, Duties and Plugin
data. In a Shared Tenant, a Workspace is either `Open` to all Tenant
Members or `Restricted` to explicitly added Workspace Members. Everyone
with access to a Workspace can read all its Tasks and Artifacts,
including those from before they joined.

**Tenant Owner** is a person with full authority over a Tenant, including
billing, role assignment and deletion. Every Tenant keeps at least one
Tenant Owner.

**Tenant Administrator** is a person authorized to manage the Tenant
Registry, run the Tenant Configurator, invite people and create
Workspaces. Reading a `Restricted` Workspace's Tasks or Memory still
requires explicitly joining it as a Workspace Member with audited history
acknowledgement.

**Tenant Member** is a person in a Shared Tenant who can use `Open`
Workspaces and any `Restricted` Workspaces they are added to, together
with the Tenant Registry definitions permitted there.

**Workspace Member** is a person granted access to a `Restricted`
Workspace.

**Invitation** is an offer to join a Shared Tenant, optionally naming
initial Workspaces. Both the person sending an access grant to a
Workspace and the person accepting it must acknowledge that joining
exposes existing Task and Artifact history.

**Requester** is the person asking for work, directly or through a Duty.
Only the Requester can agree to a change of Goal.

**MCP client** is an outside tool that a person authorizes to act in their
name within selected Tenants. It never joins a Task as a Participant.
_Avoid_: Harness Bridge, outside harness

### Shared Tasks and participation

**Task proposal** is a suggested Goal for independent work in a Workspace.
It has no Participants and appears only in the Inbox of the originating
Task's Requester.

**Originating Task** is the Task whose Participant identified the work or
whose end prompted Dreaming to discover it. Other Tasks may supply
evidence without becoming the originating Task.

**Task** is one request with one Goal, one outcome and limits shared by
all its Runs. Work begins immediately with three Participants by default,
or any permitted number up to 1,024 that the Requester chooses, including
one.

**Goal** is the whole result the Task must achieve. The initial request
sets revision 1.

**Goal revision** is an immutable statement of the Goal. When the
Requester agrees to a substantive change, the new revision invalidates
pending and queued submissions for earlier revisions.

**Agent** is a versioned definition in the Tenant Registry specifying
instructions, an execution engine (an internal Model or an External Agent
over ACP) and bound capabilities. Several Runs can use the same Agent
version at once.

**Run** (`TaskRun`) is one durable execution of an Agent version with its
own conversation and Scratch Space. A Run has one role, chosen from
`Participant`, `GoalJudge` and `Dreaming`.

**Participant** is a Run that chooses work, asks for help, shares findings
and can submit a result. Participants are equal peers with no power to
assign work to one another or declare success.

**Participant list** shows who is working on the Task, their specialties,
current states, announced work, Work Claims, published Artifacts and
reasons for waiting. Each entry identifies one Run of an Agent.

**Task-local Agent** is a specialist a Participant creates within the
limits of the creating Participant’s capabilities. It gains no extra access or Slot,
and reuse in another Task requires a person to save its definition.

**External Agent** is an Agent backed by an Agent Client Protocol (ACP)
adapter (`Claude Code`, `Codex` or `Antigravity`) that participates as an
equal peer or Goal judge using Agent Plugins 1.0.0 Skills and MCP tools,
under the same access, publication and usage accounting rules.

**Help request** is a request for another Participant. Aidash combines
duplicates and checks Task concurrency and available Slots before
admitting a Run.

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

**Run recipient** is a specific Participant Run addressed by a Message.
Addressing a Run determines who gets a direct Notice while the Message
stays visible in the Task conversation.

**Open question** is a question addressed to the Task's Participants
as a group. An open question alone does not keep a Participant from
retiring.

**Shared Task Context** is the common view of one Task's Goal, shared
inputs, discussion, claims and published results available to its peers.

**Board** is a projection of selected Messages showing current Work Claim
status and referenced Artifact versions. Conversation and Board share
the same replies, search results and unread history.

**Graph View** shows a Task's Participants, Goal judgments, Dreaming,
Work Claims, Artifacts, Messages and execution activity live or in
chronological replay. It shows who contacted whom, which Runs are
waiting for peers and when a Notice interrupted work.

**Announcement** is a Board Message describing intended work. Several
Participants can explore the same question without reserving anything.

**Workspace file** is a shared input or reference with immutable versions.
A version identifies the exact input that a Run used.

**Scratch Space** is a Run's private working storage, created for that Run
and reclaimed when it ends. Only the same Run can resume from its newest
verified checkpoint, with any gap since the checkpoint visible.

**Scratch checkpoint** is a recovery point for one Run. It contains the
Run's retained working files and the information needed to rebuild its
dependencies.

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
for cleanup. Peers waiting for the claim have priority in arrival order
ahead of the previous holder, even while they have no Slot.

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

**Model Family** is the vendor or model lineage shared by models that
inherit the same training blind spots, derived from a catalog identifier
or declared on a Keyless endpoint definition. Goal judgment treats
variants within one family as non-independent and treats a Keyless
endpoint with no declared family as unverified (ADR 0270).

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

**Connection** is the access configured in a Tenant Registry to a
particular account, set of destinations and permitted operations, open to
all Workspaces in the Tenant or restricted to selected Workspaces. Using a
Connection reveals no credentials to the caller.

**Personal subscription OAuth** lets a person use their own subscription
account (a ChatGPT Plan Connection for internal Models or a personal OAuth
profile for an External Agent) across the Workspaces of their Personal
Tenant only. A Shared Tenant uses shared API-key or Gateway Connections
from its Tenant Registry and never falls back to a person's account.

**Tenant secret** is a write-only credential in a Tenant Registry
restricted to named hosts. Purging the Tenant purges its secrets.

**Egress gateway** mediates outbound traffic, attaches credentials and
meters usage. Revocation cuts off active connections as well as new calls.

**Known read** is an in-scope operation known to make no external change
or new disclosure of private data. A tool's read-only declaration requires
a matching verified schema digest and cannot grant access.

**Exact-call consent** is the Requester's or Owner's permission for a
change, new private disclosure or uncertain effect within a Connection's
scope. It binds the Connection, destination, operation, target and exact
arguments, so a change requires new consent.

**External Operation** (`ExternalOperation`) is the record of one intended
action shared by Runs and retries. A distinct request can justify repeating
the same action even when its arguments match.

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
The outcome stays unknown, the operation stays unsettled and no resend
is authorized.

### Workspace Memory

**Workspace Memory** holds reusable notes available only within one
Workspace. Learned, manually written and edited notes have equal standing
as suggestions and cannot change a Goal, grant access or authorize a call.

**Memory Summary** is a temporary selection from the Workspace Memory
notes relevant to a Run's current work. It has no authority of its own.

**Memory Lookup** (`memory_lookup`) is an Agent's explicit search for
Workspace Memory notes. Both lookup and automatic summaries respect the
reader's current access and each source's availability.

**Memory search terms** are descriptions, keywords, tags and trigger
phrases that help readers find a note. Generated tags preserve proper
names in their original spelling and use English for business concepts.

**Workspace synonym dictionary** records equivalent terms and abbreviations
as used in one Workspace. The same abbreviation can mean something
different in another Workspace.

**Source item** is the exact shared item and version a note depends on.
Withdrawing it immediately hides the note, even in cached results.

**Memory note** is an editable suggestion that can stand alone when a
person writes it without a source. Notes from items that can be withdrawn
separately stay separate.

**Memory note kind** distinguishes a recorded fact, an inference drawn
from observations and a recommendation for future work.

**Inference note** is a conclusion drawn from observations in one
Workspace. It depends on the original observations even when another
inference led to it.

**Dreaming** is a background Run using an internal Model from the Tenant
Registry that extracts and organizes notes within one Workspace after a
Task ends. It starts enabled in Workspaces of a Personal Tenant and stays
off in Workspaces of a Shared Tenant until a Tenant Administrator opts in.

**Memory edit** is a person's change to or deletion of a note. Dreaming
rechecks the revision, deletion and source availability before saving,
so late results cannot undo edits or restore deleted notes.

### Skills and Plugins

**Marketplace** distributes versioned packages, including Plugins.
Acquiring a package leaves Workspace access unchanged.

**Skill** is a set of instructions and supporting material for a kind of
work. A Skill can stand alone or belong to a Plugin.

**Plugin** is an Agent Plugins 1.0.0 package of Skills and Model Context
Protocol (MCP) servers. An Agent version pins its Plugins and
dependencies to exact versions, and External Agents receive Aidash's
Shared Task coordination tools and bound capabilities in the same Agent
Plugins 1.0.0 format.

**Plugin source** identifies a Marketplace release, a directory at a
GitHub commit, an immutable Artifact version copied into the Tenant
Registry as a self-contained package snapshot, or the files that the Tenant
Configurator wrote. All four undergo the same package checks.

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

**Initial Agents** are the required starters for a Duty's Tasks. The
Requester selects each Agent and the number of Runs it starts.

**Additional Agents** are the Agents the Requester makes available for
help on that Duty's Tasks. All Participants have equal standing.

**Case key** identifies a business matter across Tasks in one Workspace
and distinguishes identifiers from different issuers. A shared key signals
possible overlap and confers no ownership. A manual Task or a Duty's Task
may concern several cases or none.

**Duty event** is an input from a schedule, webhook, Workspace event or
poll. Aidash records each distinct event once per Duty and delivers it
once to a matching explicit wait if one exists.

**Duty event chain** is the sequence of events that led from an initial
observation to a later Duty event. Each receiving Duty acts for its own
Requester.

**Watcher** polls a permitted Connection for Duty events without a model
call. Event data cannot change the Requester, Goal or access.

**Duty filter** runs without a model call on events that match no explicit
wait. Each eligible delivery starts one ordinary Task, and a busy Duty
keeps distinct events in order.

**Event coalescing** is an opt-in rule for state updates that retains
only the latest pending value per key for delivery while preserving the
full event history.

**Advance consent** is a Tenant Owner's or Tenant Administrator's
time-limited permission for a recurring Duty action on a specific
Connection, destination, operation and target. Aidash rechecks the grant
and current access at execution time.

**Notice** tells a Run about a question, mention, reply, Goal revision or
unread Board changes. Only Aidash enforces stops and access loss, which
take effect immediately even during a call, regardless of Notice delivery.

**Run Inbox** holds a Run's unread Notices and tracks which Board updates
the Agent has been shown.

**Notice budget** is the share of a whole turn's context available for
Notice excerpts and summaries, including those shown alongside tool
responses. A Run can still learn that an Urgent Notice or Goal revision
has arrived when this budget is exhausted.

**Notice presentation** is the inclusion of a Notice's content in the
Run's saved context for the Agent. An identifier alone leaves it unread,
and presentation does not prove the Agent acted on it.

**Notice priority** determines when a Participant hears about a change.
Normal Notices appear in the next turn's summary, high priority Notices
at the next safe opportunity and urgent Notices can interrupt inference.

**Urgent Notice** asks a Run to reconsider its work and can interrupt
inference when safe. Aidash sends one to every Participant when the
Requester approves a Goal revision.

**Peer Wait** is a Participant's pause without a Slot or any Work Claims
while it waits for a reply, an Artifact or another chosen condition.
It ends on a match, an Urgent Notice, its deadline or the loss of all
remaining options.

**Run Activity** records a Run's model dispatches or ACP turns, tool
executions, plan updates, coordination calls, Notice delivery, waits and
source material bytes delivered to the model over time. People with
Workspace access can read it, but other Runs cannot. It excludes full
model requests, secret values, credential profiles, Memory note contents
and withdrawn sources.

**Run Alert** (`RunAlert`) warns a Task's Requester and administrators
about an overdue model reply or wait, lack of progress, blocked Notice
delivery, repeated identical tool calls or consecutive tool failures.
An authorized person can stop that Run alone, replace a Participant with
a fresh Run of the same Agent, ask it in the Task conversation or
acknowledge the alert.

### Spending and execution

**Inference attempt** is the record of one model call, written before
dispatch. Aidash settles the reported cost and token usage once against
this original attempt. A late receipt still counts after the Run retires
or its Work Claim expires.

**Spending** is what the Inference attempts of a Tenant, Workspace or Task
used. It keeps the known cost of metered calls apart from the number of
calls included in a subscription and the number of calls with an unknown
price. Aidash sets no money limit and reserves no estimated cost before
dispatch. A shared API key relies on the limit set in the provider account.

**Worker** supplies execution capacity for steps from many Runs. Changing
the number of Workers leaves Task participation and Run identities intact.

**Slot** is one unit of Worker capacity. A Run waiting for a peer, a
person or an external result does not need a Slot.

**Execution Pod** is a temporary execution environment dedicated to one
Run. The same Run can reuse it across execution generations or continue
in a replacement Pod.

**Sandbox** is the isolated environment of an Execution Pod where commands,
package installers and Plugin servers run on the Scratch Space without
access to personal OAuth credentials.

**Authentication environment** is a separate environment in an Execution Pod
that holds an External Agent's local personal OAuth credentials for one turn
and delegates command and Plugin server execution to the Sandbox.

**Execution generation** identifies a Worker's current lease to execute
a Run. Acquiring the lease advances the generation, blocking stale writes
and revoking the previous generation's Egress access.

**Recovery** resumes the same Run after interruption. Replacing an Agent
starts a new Run with its own Scratch Space.

**Worker demand** measures the Slots needed for active and actionable work.
Ready Runs and help requests, due Duty events or polls, resolved waits,
expired leases and undelivered outcomes can each wake the pool from zero.
