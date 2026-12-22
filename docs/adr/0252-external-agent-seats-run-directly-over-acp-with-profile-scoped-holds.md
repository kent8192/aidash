---
status: proposed
---

# 0252. External Agent seats run directly over ACP with profile-scoped holds

Decided on 2026-12-20 in the #2076 architecture grilling and hardened after advisor review. This amends:

- [ADR 0187](0187-aidash-agents-call-external-harnesses-over-acp.md): adds direct Topology seat execution alongside `external_agent_delegate`, defines `ExternalAgentSignal` and unified Operation replayability, and separates Profile credentials from per-Run ACP session state.
- [ADR 0188](0188-a-preinstalled-tool-asks-for-sign-in-only-when-a-call-is-refused.md): aligns Cloud and Dedicated Claude Code `ApiKeyHold` for missing `anthropic_api_key` with effective-secret re-evaluation while keeping refused entered keys as explicit failures or Interventions.
- [ADR 0193](0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md): replaces Work Queue string failure tokens with typed `ExternalAgentSignal`, persists generation-scoped multi-profile holds, wires ACP responses and throttles into AIMD evaluation, and specifies Kubernetes snapshot isolation for `EphemeralSnapshot`.
- [ADR 0209](0209-each-work-queue-item-runs-its-own-internal-topology.md): separates non-terminal profile holds from terminal item settlement so multi-Participant items keep healthy siblings alive, and clarifies disconnect AIMD halving.
- [ADR 0211](0211-evidence-for-a-work-queue-item.md): restricts External Agent seats at admission when a Work Queue declares evidence or independent-reading requirements that an ACP seat cannot satisfy.
- [ADR 0216](0216-return-held-work-before-failing-a-team.md): defines per-held-work and `request_id` Host Return routing and cross-item isolation when multiple items Ask one External Agent seat.
- [ADR 0221](0221-a-run-reads-only-its-run-inputs-and-the-recheck-follows-them.md): applies `Audience`, `Run Input`, and `Read Recheck` end to end across ACP seat staging, continuation, settlement, and downstream handoffs.
- [ADR 0227](0227-run-execution-state-machine-interventions-and-card-progress-ownership.md) (#1960): adopts generation-scoped `HoldReleased` and consolidates #1934 PR 4 scoped ACP holds into #2076 PR 3.
- [ADR 0231](0231-every-suspended-run-and-wait-carries-a-typed-resolver.md) (#2047): adds a per-Run `WaitResolver::ProfileHold` subscription backed by a Profile Coordinator so Run cancellation never strands sibling waiters.

It integrates with [ADR 0184](0184-share-outages-by-dependency.md) (Shared Outages), [ADR 0189](0189-check-conducted-read-dependencies-before-handoff.md) (conducted read checks), [ADR 0196](0196-outside-failures-are-typed-not-flattened.md) (typed outside failures), [ADR 0207](0207-a-topology-is-its-written-threads-and-names-no-shape.md) (written-thread Topologies), the database lock hierarchy proposed in #2032, and ADRs 0235 to 0237 (#2018 Rust `aidash-acp` and `aidash-runner`).

## Context

In `origin/develop/0.1.0`, External Agent support split into two disconnected paths.

The preinstalled tool `external_agent_delegate` works for an internal Aidash Agent calling an External harness through `aidash-application/src/external_agent/jobs.rs`. By contrast, `Participant::ExternalAgent` seats in Topologies cannot run end to end for five structural reasons:

1. **Missing seat execution runtime and end-to-end authorization.** Registry entries of kind `external_agent` hold only `harness`, `model`, and `guidance`, with no Aidash LLM model or Binding snapshot. `work_queues.rs` still delegates item Tasks as internal Agent Runs, while `subnodes.rs`, `admission.rs`, `guard.rs`, `conductor.rs`, and `external_agent/jobs.rs` all require an internal `kind == "agent"` subject, `AgentConfig`, and `permits(TOOL)` / `require_builtin(TOOL)`. `teams.rs` temporarily refuses all non-Work-Queue External Agent seats (#1414).
2. **Serialized Runner profile mounts and entangled session state.** `WorkQueueState` declares `AcpProfileMode::EphemeralSnapshot` (ADR 0193), yet Runner mounts a single `ReadWriteOncePod` PVC directly and serializes all jobs per profile to concurrency 1 (`profile_owners`). Moreover, `aidash-acp` sets `HOME=/profile`, mixing master OAuth credentials with harness-local session files.
3. **Disconnected string-token failures and Run-bound holds.** `work_queues.rs` matches `EXTERNAL_AGENT_SIGN_IN`, `EXTERNAL_AGENT_ALLOWANCE_EXHAUSTED`, and `EXTERNAL_AGENT_UNKNOWN_DISCONNECT` substrings that no producer emits (#1938), hardcodes `AcpProfileKey` to `("requester", "external_agent")`, and never calls `HoldReleased`, `resume_after_sign_in`, or `resume_after_outage` (#1451). Existing `HumanRequest` rows belong to a single `run_id` (`verify_wait_resolver` in #2047) and close when that Run ends, so sharing one Run's request directly across sibling Runs breaks on cancellation.
4. **Settlement vs hold lifecycle conflict and missing hold generations.** Routing a profile hold through `Outcome::SignIn` triggers `topology/journal/queues.rs` settlement, which cancels surviving sibling Runs in multi-Participant items. Singular `sign_in_hold` and `outage_hold` fields overwrite across harnesses, cross-release `WaitingOutage` items, lack hold generations against delayed wakes, and leave `NeedsReconciliation` without an ADR 0231 owner.
5. **Cloud and Dedicated API-key mismatch and AIMD blind spot.** On `Cloud` and `Dedicated` deployments, Claude Code runs in `ApiKeyGateway` mode (`anthropic_api_key`) and refuses OAuth sign-in (`EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE`). Direct ACP Runs also bypass `inference_attempts`, leaving Work Queue AIMD (`work_queue_signals.rs`) blind to ACP responses and throttles.

## Decision

The guiding invariant is _Separate Before Serializing Shared State_: share only Profile credentials, authentication operations, and shared outage probes. Keep execution authority, Run Inputs, ACP session state, per-Run wait ownership, Operation replayability, and deliverable provenance scoped to each Run and Operation.

### 1. Direct host-driven ACP seat runtime and end-to-end `RunTarget` authority

`Participant::ExternalAgent` seats, both inside Work Queues and standalone (for example, a single Participant Topology naming `participants: [{"id": "worker", "external_agent": "claude-ext@1.0.0", ...}]` with `entry_points: ["worker"]` and `exit_points: ["worker"]` per ADR 0207), execute as real Aidash Runs whose admitted target is a discriminated `RunTarget`:

- `RunTarget::InternalAgent` binds an internal `kind == "agent"` Registry entry, its `BindingSnapshot`, `AgentConfig`, and internal Agent subject chain.
- `RunTarget::ExternalAgent` binds the pinned `kind == "external_agent"` Registry entry, its active Node `agent.execute` Catalog Approval, the approved Topology seat record and allowed capabilities, the delegating requester's delegation chain, and the derived `ExternalAgentAuthMode` (`SubscriptionOAuth` or `ApiKeyGateway`).

The auth mode is fixed by the Deployment Offering and the harness. One Deployment never runs the same harness in both modes, so `AcpProfileKey` does not contain the mode. If a Deployment ever has to offer both modes for one harness, the mode must join the key first.

`RunTarget` drives the entire Run lifecycle without weakening internal Agent checks:

- **Execution.** The worker executes `RunTarget::ExternalAgent` through a deterministic host-driven ACP seat driver with no wrapper Aidash LLM, reusing ACP job transport, Runner journal, `permission.rs` approval rules, history capture, and `recover_history` replay.
- **Authorization across all gates.** `subnodes.rs` (`task_for` / grant matching), `admission.rs`, `guard.rs` (Use Recheck and step continuation), `conductor.rs` (`require_handoff_reads`), and `external_agent/jobs.rs` (Operation admission and reconciliation) dispatch on `RunTarget` and distinguish `ToolDelegation` (which checks `permits(TOOL)` and `require_builtin(TOOL)`) from `DirectSeat` (which checks the pinned `external_agent` Catalog Approval and Topology seat approval). Neither path synthesizes an internal `kind == "agent"` subject for an External Agent.
- **Seat unification.** Replace `Team.external: bool` with a discriminated `SeatSpec` (`InternalAgent` or `ExternalAgent`) across `conductor.rs`, `teams.rs`, `work_queues.rs`, and `ItemParticipant`. Lift the temporary refusal in `teams.rs` only after PR 4 proves standalone and Work Queue execution end to end.

### 2. Static Topology capability rules, Host Return, and Evidence compatibility

Enforce External Agent seat capabilities at **new-document admission** (`topology_check` and `topology_apply`) while separating replay validation of historical `TopologyApplied` Journal events so existing Journals continue to replay cleanly:

- **Allowed routing.** `Participant::ExternalAgent` may act as an `entry_point`, `exit_point`, Work Queue member, recipient of `pass` or `ask`, and may declare at most one unconditional outgoing `pass`.
- **Refused routing.** Outgoing `ask`, branching multi-target `pass`, `loop` or Back Pass choice decisions, and `queue_enqueue` production are refused at admission so ACP Pods preserve ADR 0187's zero-ingress isolation.
- **Host Return and shared External Expert isolation (ADR 0216).** The host routes each completed ACP turn per held work item and `request_id`: an answered `Ask` returns only to its asker (`request_id`-scoped), and other work returns to the Conductor from an `exit_point` or along the single unconditional `pass` edge (never via Host Return into a Work Queue). When multiple Work Queue items Ask one shared External Agent seat, each Ask runs with isolated staged files, `Run Input` provenance, and ACP session state so items never leak materials across asks.
  - The seat's Run works in turns. Each turn does the Task's own work or exactly one Ask, and its prompt, staged files, session and answer belong to that work alone. An Ask always starts a new session. Asks go first, oldest first.
  - The Run saves the turn number, its inputs and its session before it admits the job, so a worker that stops in between finds the same Operation instead of dispatching a second one.
  - Every Ask and its files reach the seat as inputs whose host-set key carries the request ID. The seat never takes the ID from the text. A replacement Run is asked again for each Ask that is still open, and a seat with an open Ask does not complete. Work that another seat passed on is an input of its own too, and never a part of the Task text. The Run that wrote a text stays the producer of that input (ADR 0221), also when the work waited at a join and another Run released it, or when two Runs wrote the same text. The notice names the held work it carries, so a post that only has the same text keeps its own writer and files. A Work Queue result that reaches the seat this way is proved by the message of its own author. When no input of the seat shows that message, the host sends the same message again and never the summary of the item. One message can carry results of several items and files. With the current rights of the receiving Run, the host first checks each of these items and files, the message, and what its recorded producer read. It sends the whole message or nothing. A replacement Run gets a copy with attachments of its own, and the host's file list in it names their IDs. When the message does not exist any more, or when one part cannot be checked or copied, its results stay undelivered and reported.
  - The answer goes back as a host `work_return` with a key made from the Operation. When the team holds the send back, the seat tries again later under a new key. When the team still expects work from the seat, the Run parks in `TaskWait` instead of completing.
- **Evidence and independent-reading admission check (ADR 0211).** Validate that any Work Queue containing an External Agent seat does not declare incompatible `evidence_requirements` or independent-reading contracts (such as `work_queues/readings.rs` requiring `file_read` plus `work_return` while suppressing normal inputs). Refuse unsupported combinations at admission rather than breaking reading isolation or failing mid-run.

### 3. ADR 0221 provenance, Task Layer staging, and ACP session isolation

- **Strict ADR 0221 `Run Input` and `Read Recheck`.** Requester read permission alone is never sufficient to stage a file into an ACP Pod. Every input handed to an External Agent seat tracks its receiving Run, source content and version, SHA-256 digest, producer, `Audience` (`Run`, `Item`, or `Subnode`), and delegation chain. The host verifies `Read Recheck` at staging, session continuation, settlement, and downstream handoff, and never widens ADR 0110's Subnode creator Task-handoff exception to attachments or prior ACP histories.
- **Bidirectional Task Layer staging.** Before dispatching an ACP seat job, the host stages only admitted `Run Input` attachments and declared Work Queue item inputs (within workspace byte and file limits) into ACP `/work`. On completion, the host exports created and modified files back into the seat's Task Layer (under `/work/queues/<queue>/<item_id>/` for Work Queue items) so Fold conflict checks, Goal Judge (`aidash_item_evidence`), and downstream handoffs behave identically to internal Agent seats.
  - The host selects the materials; the seat's Agent names none. They are the attachments of the messages this turn sends, the inputs the queue item declares (paths in `/work` and Drive files), and the files already in the Item Output Folder, which carry an earlier Participant's work.
  - A declared input that a seat cannot read, such as a file of an Aidash Agent version, fails the admission. The seat never starts without it. A declared path that names no file fails the same way; only the Item Output Folder may be absent. A text input is a path when it starts with `/work/`, also with spaces in it. Without that prefix, also when it starts with `work/`, it is one only when it has no spaces and either ends with `/` or is a file with an extension inside a folder; every ending after a dot is an extension, such as `.001`. Every other text is plain words: it stages no file, also when a file has the same name.
  - The Runner lists the `/work` files while no database transaction is open (ADR 0219). The admission then checks the authority and the database's part again, and staging refuses a file whose digest changed.
  - An edited material that came from the Item Output Folder goes back to its original path. An edited copy of any other input stays a new file.
  - When a finished turn's files cannot be saved, a person decides as for an uncertain turn. The seat neither returns the answer as complete nor sends the prompt again by itself.
  - `external_agent_delegate` accepts only `file` and `scratch` materials. The other sources are for the host.
- **Separated credential vs session state and continuation.** Keep four state owners distinct:
  1.  Master credentials: owned by `(AcpProfileKey, credential_generation)`.
  2.  ACP session state: owned by `(run_id, participant, attempt, session_id)`.
  3.  Task files: owned by `(task_layer, generation)`.
  4.  Audit history: owned by `(operation_id, exchange_id)`.
- Follow-up `ask`, `pass`, and Goal Judge `not_yet` corrections within the same Task or item attempt continue the session via `continue_from_exchange` only when the harness's cross-Pod session restore is verified for the active execution mode; otherwise start an explicit fresh session (or serialize when required) rather than silently dropping session state. A `CorrectionRequest`, a full retry attempt, or a replacement Run always starts a fresh ACP session.

### 4. Boundary-typed observations, `ExternalAgentSignal`, and Operation replayability

Preserve ADR 0236's split between Runner wire observations and Application/Domain policy:

- **Dispatch proof.** Whether the prompt left the host has three states, because a boolean cannot tell "proven not sent" from "not observed":
  - `ProvenUnqueued`: the Runner reported that it never queued the prompt, or the host refused the Operation before dispatch.
  - `Queued`: the Runner reported that it queued the prompt.
  - `Unknown`: no observation exists. A lost Runner response, a missing field and a signal stored before this field existed are all `Unknown`.
- **Runner wire layer (`aidash-runner-protocol`).** Runner reports physical execution facts (`prompt_queued`, exit status, structured adapter failure code with `Unknown(String)` preservation, `resets_at_unix`, `retry_after_secs`, partial history, and artifacts). Runner never creates `human_requests.id` or decides recovery policy.
- **Application and Domain layer (`aidash-domain::external_agent`).** Application validates observations against the authorized `AcpProfileKey { tenant: String, requester_subject: String, harness: Harness }` and maps them into closed `ExternalAgentSignal` variants. Every variant also carries `dispatch: DispatchProof`, so no later stage can open a hold or retry without it (the variants embed cleanly into #2075 `BoundaryFailure` for terminal outcomes while remaining distinct from terminal settlement when non-terminal):
  - `SignInRequired { profile: AcpProfileKey, credential_generation: u64, dispatch: DispatchProof }`
  - `ApiKeyRequired { profile: AcpProfileKey, secret_name: String, reason: String, dispatch: DispatchProof }` (missing secret only, per ADR 0188)
  - `ApiKeyRejected { profile: AcpProfileKey, secret_name: String, owner_scope: SecretOwnerScope, reason: String, dispatch: DispatchProof }` (entered secret refused with 401/403)
  - `AllowanceExhausted { profile: AcpProfileKey, resets_at: Option<DateTime<Utc>>, reason: String, dispatch: DispatchProof }` (metered fallback and silent vendor switching forbidden by type invariant)
  - `RateLimited { profile: AcpProfileKey, retry_after: Option<DateTime<Utc>>, reason: String, dispatch: DispatchProof }`
  - `SignInDeclined { profile: AcpProfileKey, reason: String, dispatch: DispatchProof }` (the requester refused the sign-in that this Operation drove; only the host establishes it, and it always fails)
  - `UnknownDisconnect { profile: AcpProfileKey, exchange_id: Uuid, session_id: Option<String>, detail: String, dispatch: DispatchProof }`
- A result fenced as a stale credential generation keeps its dispatch proof and its replayability verdict. An old generation says nothing about whether the prompt had effects.
- Adapters cannot report reasons that only the host may establish, such as `disconnected` and `cancelled_before_prompt`.
- Delete `SIGN_IN_TOKEN`, `ALLOWANCE_TOKEN`, `DISCONNECT_TOKEN`, and placeholder `("requester", "external_agent")` keys, and enforce their absence in `scripts/static_checks.py`.
- **Unified Operation replayability (all failure kinds).** `recover_history` collects evidence for inspection but never proves zero external side effects (ADR 0187). Automatic retry for every signal is allowed only when the dispatch proof is `ProvenUnqueued`, when an explicit idempotency guarantee holds, or when execution constraints make external effects impossible. This includes the retry that follows a released hold, so a hold opens only when replay is safe. `Queued` and `Unknown` both leave the Operation `uncertain`, with its specific failure reason kept, until reconciled by a person (`HumanRequest`, matching `CONTEXT.md` Uncertain Call) with `retry`, `accept_partial`, or `fail`. Choosing `accept_partial` resolves uncertainty only and never bypasses Goal Judge, Fold, or #2075 deliverable verification. In a Work Queue, `NeedsReconciliation` holds only the affected item while AIMD halves concurrency and healthy siblings continue.
  - The affected Run stays alive and waits in `Reconciliation` for the answer. `retry` starts a new turn, `accept_partial` takes the recorded response as the answer, and `fail` ends the work of that turn: the Run for the Task's own work, only that Ask for an Ask.

### 5. Runner physical profile snapshot isolation and PR 2 parity requirements

Because Kubernetes `ReadWriteOncePod` (RWOP) locks a PVC for a Pod's entire lifetime, mounting the master PVC inside an execution Pod's init container does not allow concurrent Pods. Extend `/v3/external-agent-jobs` with capability-negotiated `profile_mode: AcpProfileMode` (`EphemeralSnapshot` or `MasterSerialized`). `MasterSerialized` is the default for every OAuth profile, and older Runners always use it:

- **Physical snapshot mechanism for `EphemeralSnapshot`.**
  - In `ApiKeyGateway` mode, the Pod mounts a clean `emptyDir` and never touches a master PVC.
  - A harness uses OAuth snapshots only when it is on an explicit allowlist (`snapshot_harnesses`). Adding a harness needs a recorded test showing that a refresh from a cloned token does not invalidate the master profile (RFC 9700 §4.14). The allowlist ships empty.
  - For an allowlisted OAuth profile, use per-job independent PVC clones when the StorageClass supports CSI `VolumeSnapshot` or PVC cloning; where CSI cloning is unavailable, use a short-lived dedicated snapshotter Pod that copies master `/profile` into an isolated job volume and exits immediately (respecting ADR 0187's token-isolation boundary so credentials never pass through the Runner process or leave the cluster storage boundary). The snapshot copies the profile's entries and not the volume root's metadata, creates the Pod before it waits for a `WaitForFirstConsumer` claim to bind, and refuses a storage class that does not delete its volumes.
  - `EphemeralSnapshot` jobs never write back to master `/profile`.
- **Session state comes first.** A job that continues a session or recovers history needs session storage that outlives its Pod. Until the Runner has storage for ACP sessions that is separate from credentials and works across Pods, it advertises neither `EphemeralSnapshot` nor `gateway_ephemeral_profile`, and every job runs as `MasterSerialized`.
- **Reader-writer barrier and credential generation fencing.** `MasterSerialized` (`authenticate` and explicit refresh) waits only for in-flight snapshot/clone creation to finish and blocks new snapshot creation until authentication completes; already-running `EphemeralSnapshot` Pods finish on their own isolated copies. Completing `MasterSerialized` increments `credential_generation`; late authentication failures reported by older-generation Pods do not open a fresh Login job. Tool delegation and direct seats both record `credential_generation` when they admit the Operation, so both can be fenced.
- **Rust Runner PR 2 parity gate (#2068 / #2070).** PR 2 requires full bidirectional permission relay (`session/request_permission` to `permission_answer`), streaming ACP history capture across interruption, restart recovery, and explicit handling of absent partial artifacts on failed or disconnected jobs.

### 6. Profile Coordinator, per-Run `WaitResolver::ProfileHold`, generation-scoped Holds, and Card Writer

Separate Profile state ownership from per-Run and per-Queue recovery:

| Responsibility                                                              | Owner                                                                   |
| --------------------------------------------------------------------------- | ----------------------------------------------------------------------- |
| Credential generation, Login job, coalesced sign-in / missing-API-key state | Profile Coordinator (keyed by `AcpProfileKey`)                          |
| Person-visible sign-in or API-key request                                   | Coordinator-owned request (independent of any single Run's lifetime)    |
| Individual Run suspension & recovery obligation                             | Per-Run durable profile wait subscription (`WaitResolver::ProfileHold`) |
| Work Queue admission, item slot readmission, and Journal transitions        | Card Writer under Card lock                                             |
| Uncertain external Operation reconciliation                                 | Operation-scoped `HumanRequest` (`NeedsReconciliation`)                 |

- **Coalesced OAuth sign-in (`SignInRequired`).** One active coordinator hold (`hold_id`, `hold_generation`, `AcpProfileKey`) and one `MasterSerialized` Login job serve every waiting Run and Work Queue without coupling to any single Run's cancellation lifecycle.
  - Completion increments `credential_generation`, records durable wake obligations targeting each subscribed Run and `(queue, hold_id, hold_generation, item, attempt, participant)`, and issues `PostCommitWakes` as a fast path alongside periodic sweep without acquiring Card head locks inside Operation or Coordinator transactions (preserving the lock hierarchy proposed in #2032 and the ADR 0227 invariants).
  - The job that owns the sign-in can end without an answer, for example because a person cancels its Run. The hold then stays open and the coordinator elects its oldest waiter: `ProfileHoldResolution::Trial` lets that one item or Run try the account while the others keep waiting. If the account still refuses, it becomes the new owner of the sign-in. The same election is the representative probe of an allowance outage without a reset time.
  - Every open hold has a `due_at`. The periodic sweep reads due profiles in pages in the order of `(due_at, id)`, so no number of open holds keeps one from being checked. It also closes a hold that nobody waits for.
  - Explicit decline (`SignInDeclined`) resolves subscribed waits as an authorization refusal without retrying, tripping the Circuit Breaker, or re-opening a sign-in prompt.
  - Expiry (`SignInExpired`, 1800 seconds) moves waiters into a resumable paused hold/Intervention so queued work is not lost.
- **API-key handling (`ApiKeyRequired` vs `ApiKeyRejected`, ADR 0188).**
  - An API-key hold and an `ApiKeyRejected` signal record the effective `SecretOwnerScope`: the owner, personal or Tenant, of the Secret the Gateway resolved for that Operation. It is never assumed to be the Tenant.
  - Missing `anthropic_api_key` enters a coordinator `ApiKeyHold` (coalesced request, never OAuth loopback). Any personal or Tenant `anthropic_api_key` write triggers effective-secret re-evaluation (respecting personal-over-Tenant precedence, owner, version, allowed host, and policy); if now usable, Card Writer wakes waiting Runs and queues and closes the request. Explicit requester answers (`retry` / `decline`) are also honored.
  - A refused entered key (`ApiKeyRejected`, 401/403) does not silently loop in `ApiKeyHold`; it fails explicitly or opens a clear Intervention naming the rejected secret scope (personal vs Tenant) so a Tenant key update cannot be shadowed silently by a broken personal key.
- **Shared subscription allowance outage (`AllowanceExhausted`, ADR 0184).** Joins `dependency_outages` under `DependencyScope::ExternalAgentAllowance(AcpProfileKey)` with transactional or durable outbox wake handoff (never opening an isolated untracked DB transaction), a safe representative probe and re-election policy that avoids all-paused probe starvation, and an explicit owner/Intervention when `resets_at` is unknown (ADR 0231). A Run whose delegated exchange used up the allowance joins the same outage and goes on with its receipt when the outage ends. Its exchange is never sent again, so it is never chosen as the probe. When only such Runs wait, the answer of the person (`retry` or `decline`) or completed work on the same account ends the outage. The save with which a Run goes on also ends its wait, so a release that a stopped worker read still wakes the Run. Each seat remains bound to one harness; switching requires explicit requester approval.
- **Non-destructive Hold lifecycle & AIMD wiring.** Entering a profile hold does not route through terminal `Outcome::SignIn` settlement (`CancelRun`). Instead, per ADR 0227, healthy sibling Runs in a multi-Participant item keep running; the held Run either parks in `WaitResolver::ProfileHold` or returns its queue slot safely when replayable (`ProvenUnqueued`) and re-enters via `Readmitted` through normal concurrency admission (never bypassing `max_concurrency` on wake). ACP responses and `RateLimited` throttles are persisted into the Work Queue evaluation window (`work_queue_signals.rs`) alongside `inference_attempts` so AIMD scales accurately.
- **Holds belong to items, not to the queue.**
  - An item records the set of holds it waits for (`held_by_hold_ids`) and becomes runnable when the set is empty. Items that wait for no hold keep dispatching.
  - Resolving a hold wakes every Participant that waits for it, in every linked item, whichever Participant the event names.
  - A released item stays in `WaitingForRecovery` until `Readmitted` takes a slot, so it keeps the document its attempt started under. `ItemDispatched` is refused while the attempt is alive.
  - The queue keeps the highest resolved generation per `(profile, kind)` and refuses a `ProfileHoldOpened` at or below it.
  - A newer generation opens next to an older one whose resolution is not delivered yet. The items of the older one keep waiting for that resolution, so a refusal never turns into a later release.
  - The item that drove a declined sign-in ends the same way as its waiters: `SignInDeclined` settles it as refused, without a retry and without counting towards the Circuit Breaker.
  - A declined hold ends its items as failed: it ends the Item Task and cancels live sibling Runs and Tasks. It does not count towards the Circuit Breaker.
- **Journal and Serde backward compatibility.**
  - Persist Work Queue profile holds as an explicit `Vec<ProfileHoldRecord>` keyed by `(hold_id, profile, kind, generation)` (never a `BTreeMap` with a struct key, which fails `serde_json::to_value`), allowing simultaneous auth and outage holds on the same profile.
  - Retain deserialization support for legacy `Outcome` variants, legacy `HoldReleased { sign_in: bool }`, and historical placeholder profiles (quarantining unrecoverable legacy placeholders safely instead of guessing a requester). Update `web/src/topology/` views to render multiple active profile holds cleanly.

## Considered options

- **Wrapper Aidash LLM Agent per External Agent seat.** Rejected. Registry `external_agent` entries own no Aidash LLM model, wrapper turns add double LLM cost and latency per Work Queue item, and intermediary prose makes failure classification non-deterministic.
- **In-Pod MCP bridge for general Topology routing (`ask`, branching `pass`, `loop`).** Rejected. Exposing Aidash routing tools inside the ACP Pod widens the zero-ingress isolation boundary of ADR 0187.
- **Init-container copy from RWOP PVC inside each execution Pod.** Rejected. Kubernetes `ReadWriteOncePod` binds the PVC to the Pod for the Pod's entire lifetime, so init containers cannot unlock parallel Pods.
- **Sharing one Run's `HumanRequest` row directly across sibling Runs.** Rejected. Violates ADR 0231 (`human_requests.run_id == waiting_run.id`) and strands sibling Runs whenever the originating Run cancels.
- **Treating `recover_history` transcript inspection as proof of zero external side effects.** Rejected. ADR 0187 restricts Aidash's visibility to reported ACP events; replayability must rest on proven pre-prompt failure (`ProvenUnqueued`) or structural impossibility of side effects.
- **Automatic cross-harness fallback on allowance exhaustion.** Out of scope for #2076. Automatic cross-vendor switching intersects ADR 0187's data-egress authorization boundary and multiplies profile hold state; keeping one harness per seat preserves a clean boundary.

## Consequences

- Work Queue scaling on subscription-backed ACP harnesses becomes physically parallel once CSI cloning or isolated snapshotter staging lands in `aidash-runner`, while harnesses with incompatible refresh-token rotation remain safely serialized until verified.
- Standalone External Agent Topologies execute end to end with full ADR 0221 provenance, ADR 0231 wait ownership, and no `Forbidden` failures (#1414); unsupported Topology routes or ADR 0211 evidence combinations fail early at admission without breaking historical Journal replay.
- #2076 PR 3 owns the scoped ACP hold and string-token removal previously outlined for #1934 PR 4, avoiding duplicated implementation across stacks.
- Delivery proceeds in four staged PRs:
  1.  **PR 1 (Domain Contracts & Compatibility)**: ADR 0252, deduplicated `CONTEXT.md`, and `aidash-domain` types (`RunTarget`, `SeatSpec`, `AcpProfileKey`, `ExternalAgentSignal`, Operation replayability, generation-scoped `Vec<ProfileHoldRecord>`, `WaitResolver::ProfileHold`, and separated admission vs replay validation). Verified by unit/property tests for legacy Journal replay, multi-profile holds, delayed release fencing, and uncertain side-effect transitions.
  2.  **PR 2 (Runner & ACP Concurrency + Parity, on #2018)**: `aidash-runner-protocol` and Rust `aidash-runner` typed observations, bidirectional permission relay, streaming history across interruption, credential vs session separation, and physical `EphemeralSnapshot` / `MasterSerialized` isolation. Verified on real Kubernetes for parallel Pods on one profile, concurrent re-auth, cross-Pod continuation, restart recovery, and legacy Runner fallback.
  3.  **PR 3 (Coordinator, Outage, Card Writer & AIMD, on #1934 / #2017)**: Profile Coordinator, per-Run `WaitResolver::ProfileHold`, ADR 0184 `ExternalAgentAllowance` integration, Card Writer generation-scoped `HoldReleased` and `Readmitted`, AIMD ACP signal ingestion, `ApiKeyHold` / `ApiKeyRejected`, `NeedsReconciliation` `HumanRequest`, and deletion of `EXTERNAL_AGENT_*` string tokens plus `scripts/static_checks.py` guard. Verified via `external_agent_delegate` multi-Card shared waits, owner cancellation, expiry, duplicate wakes, and safe resumption.
  4.  **PR 4 (Direct Seat Runtime, Provenance & E2E)**: Direct `RunTarget::ExternalAgent` admission, grants, worker driver, Use/Read Recheck (ADR 0221), Task Layer staging/export, Host Return (ADR 0216), Evidence checks (ADR 0211), multi-hold UI updates, removal of `teams.rs` refusal, and standalone + Work Queue E2E tests (#1414, #1451, #1938).
