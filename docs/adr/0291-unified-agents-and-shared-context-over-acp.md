---
status: accepted
---

# Unified Agents and Agent Plugins 1.0.0 Shared Context over ACP

Supersedes [ADR 0252](deprecated/0252-external-agent-seats-run-directly-over-acp-with-profile-scoped-holds.md)
and integrates [ADR 0279](0279-trusted-acp-pods-and-externalized-profile-and-session-storage.md)
with [ADR 0283](0283-agents-share-a-task-and-choose-their-work.md).

An External Agent (`Claude Code`, `Codex` or `Antigravity`) must feel and
behave identically to an internal Model Agent when registered, selected for
a Shared Task, coordinated on the Board or inspected in `RunsView` and
`Graph View`. Separating `agent` and `external_agent` Registry kinds or
withholding coordination tools inside ACP Pods breaks peer equality in a
Conductor-free Shared Task.

## Decisions

### 1. One unified `Agent` definition in the Tenant Registry

Represent every Agent under one `Agent` entity in the Tenant Registry with
an execution engine discriminated between `InternalModel` (referencing a
Tenant Registry `Model`) and `ExternalAcp` (`harness`: `claude_code`,
`codex` or `antigravity`, optional harness model slug and Connection).
Both engines share the same Agent picker, version pinning (`AgentRef`),
Skills, Agent Plugins 1.0.0 attachments, `Participant` and `GoalJudge`
eligibility and Task limits (up to 1,024 concurrent Runs). `Dreaming`
runs exclusively on an `InternalModel` from the Tenant Registry.

### 2. Shared Task Context delivered as Agent Plugins 1.0.0

Deliver Aidash's Shared Task coordination surface into each gVisor-isolated
ACP Pod ([ADR 0279](0279-trusted-acp-pods-and-externalized-profile-and-session-storage.md))
as a built-in **Agent Plugins 1.0.0** package (`plugin.json`, coordination
`skills/` and a local stdio `mcp.json` server served by `aidash-acp` over
the single-Operation `/internal/acp/v1` control channel), alongside any
pinned Tenant Registry `Skills` and enabled `Agent Plugins 1.0.0` bound to
that Agent version.

- **Real-time Notice synchronization.** Task stops, Task completion and
  access loss immediately deliver an ACP `CancelNotification`
  and revoke the execution generation's Egress access. Non-interrupting
  `RunInbox` Notices (Goal revisions, direct questions and mentions, peer
  Work Claim or Artifact updates, Judge defect reports and stall warnings)
  piggyback onto every coordination MCP tool response so a long multi-step
  ACP `session/prompt` turn observes peer progress in real time.
- **`EndTurn` harmonization.** When an ACP `session/prompt` returns
  `EndTurn`:
  1. If the Agent called `retire`, release its Work Claims and retire.
  2. If the Agent entered a human question or `Exact-call consent` wait,
     persist `/session` and `/work` archives to `BlobStore`, release the
     Worker Slot and wait.
  3. If unread `RunInbox` Notices arrived before `EndTurn` settled, deliver
     them immediately as the next `session/prompt` turn on the **same ACP
     session** instead of retiring prematurely.
  4. Otherwise, record any unposted final summary as a Board `Finding` and
     retire cleanly.
- **Filesystem and data-trust boundary.** `/work` inside the ACP Pod is the
  Run's private Scratch Space, checkpointed alongside `/session` for
  same-Run recovery and never auto-published on turn end. Mount `/context`
  read-only with the current Goal, Workspace file index and published
  Artifact index, and materialize requested Workspace files or peer
  Artifacts into `/context/files/...` and `/context/artifacts/...` on demand
  via MCP so the harness's native `Read`, `Grep` and `Bash` tools inspect
  them directly. Sharing outputs uses explicit `artifact_publish` and
  `candidate_submit` calls. Wrap Board posts, Memory notes and peer
  Artifacts in untrusted data envelopes; `server` enforces `RunAuthority`
  on every call.

### 3. Symmetric sandbox permissions and credential isolation

Match `aidash-harness` isolation rules without exception:

- **Local sandbox vs external consent.** While the Run's execution lease is
  valid, `PermissionBroker` automatically grants `AllowOnce` to ACP
  `session/request_permission` queries confined to `/work`, `/tmp` and
  read-only `/context`, and rejects direct `/profile` access. Outbound
  network traffic passes through the Egress gateway, and any external
  change or private disclosure through a `Connection` reserves the same
  Task-shared `ExternalOperation` record and `Exact-call consent` as an
  internal Model Run.
- **`Personal Tenant` vs `Shared Tenant` credentials.** Personal
  subscription OAuth (`SubscriptionOAuth` for `Claude Code`, `Codex` and
  `Antigravity`, matching ChatGPT Plan Connections in `aidash-harness`) is
  permitted only in a `Personal Tenant`. In a `Shared Tenant`, all Runs
  (internal Model and External ACP alike, across `Claude Code`, `Codex`
  and `Antigravity`) authenticate exclusively through shared API-key or
  Gateway `Connections` in the Tenant Registry.
- **One `Inference attempt` per metered request.** Before the gateway
  forwards a metered request of an External Agent, write down its attempt,
  then settle the reported cost and tokens against it once. The ACP turn
  around these requests adds no cost of its own, so nothing counts twice.
  Aidash reserves no money for a request
  ([ADR 0285](0285-sharing-and-spending-follow-the-workspace.md#spending)).

### 4. Unified `Run Activity` observability

Persist a unified Workspace-scoped `Run Activity` stream for both
`aidash-harness` and `aidash-acp` covering model dispatches and ACP turns,
tool calls and statuses, plan updates, coordination calls, usage/token
settlements and source bytes delivered to the model (excluding `/profile`
and raw Secrets). Stream live updates over the Workspace/Task SSE endpoint
so `RunsView` and the chronological seek-bar `Graph View` render internal
and External Agent Runs with identical fidelity.

## Checks

1. Run a Shared Task mixing one internal Model Agent and one External ACP
   Agent. Verify shared Work Claims, real-time Notice delivery during a
   multi-step turn, explicit Artifact handover, Goal judgment and identical
   `Graph View` replay nodes and activity intervals.
2. Attempt to start or fall back to personal `SubscriptionOAuth` (or
   ChatGPT Plan) in a `Shared Tenant`. Verify deterministic refusal on both
   harnesses while API-key Gateway Connections succeed and meter once.
3. Race an internal Model Agent and an External ACP Agent on the same
   external notification for one Task. Verify one `ExternalOperation`
   reservation, one consent prompt and one dispatch.
