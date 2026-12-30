# Worker activation operations

Issue #71 adds a dedicated activation transport for the executing Node. PostgreSQL
remains the authority for Run eligibility, visibility, leases, input observation,
and outstanding activation responsibility. Domain event routing remains separate.

## Provisioning and roles

Run `manage migrate` with the normal database configuration, then run
`manage activation-provision` with operator NATS credentials. The latter prints
the stream name, subject, durable consumer name, and creation timestamp. Use the same Node ID,
namespace, retention, and replication settings as the runtime. The command creates
missing objects and validates existing ones; it does not delete/reset consumers.
A mismatch is a configuration error and puts runtime activation into recovery.

Provisioning selects only `deployment.id` and `deployment.nats_url` from the same composed
settings as the runtime: base/profile TOML, interpolated variables and the legacy
`AIDASH_DEPLOYMENT_ID` / `NATS_URL` deployment inputs. It does not require database, API
or provider secrets. `AIDASH_ACTIVATION_NATS_URL` overrides the selected broker
connection in both provisioning and runtime. The `aidash` compatibility binary
runs the same registered Reinhardt commands.

All runtime roles publish. Only `worker` and `serve` consume the shared
`workers-v1` durable pull consumer. Each free slot requests one reference and
retains its capacity until its leased durable step ends. Server-only processes
never pull or acknowledge activation messages. No consumer is tied to a Pod name.

| Configuration                        | Default         | Purpose                                                                                                                                                                                                      |
| ------------------------------------ | --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `AIDASH_ACTIVATION_NAMESPACE`        | `default`       | Stable deployment/account namespace, combined with exact Node ID and protocol version in a SHA-256 broker scope.                                                                                             |
| `AIDASH_ACTIVATION_NATS_URL`         | `node.nats_url` | Optional dedicated activation connection/role credentials. Never print this URL in diagnostics.                                                                                                              |
| `AIDASH_ACTIVATION_NATS_CREDENTIALS` | Unset           | Optional mounted NATS credentials file; takes precedence over URL credentials.                                                                                                                               |
| `AIDASH_ACTIVATION_BOOTSTRAP`        | `false`         | Explicit local-development creation of identical objects; production provisions separately.                                                                                                                  |
| `AIDASH_ACTIVATION_REPLICAS`         | `1`             | Broker replicas, 1–5; whoever runs the Deployment must provision matching JetStream capacity.                                                                                                                |
| `AIDASH_WORKER_SLOTS`                | `64`            | Upper bound on execution slots per process, 0–64. Step Admission decides from the Work pool how many steps run at once, and startup logs it (ADR 0153).                                                      |
| `AIDASH_TOOL_PARALLELISM`            | `1`             | 1–4 concurrent [read batch](../features/parallel-read-batches.md) calls per process. Each holds one data connection. Step Admission counts every call of a step against the shared [Work pool](database.md). |

The Helm chart exposes `activation.*`, `worker.slots`, and optional
`server.existingSecret` / `worker.existingSecret`. Role secrets may contain a
separate `AIDASH_ACTIVATION_NATS_URL`. Each role override is a complete runtime
Secret and must also include the shared database, API and provider settings.
Provider and domain-event permissions remain
independent. Database readiness and the existing 20-second drain/30-second Pod
termination grace period are unchanged; broker failure does not gate readiness.

The chart provisions a [disk-backed spool](../../deploy/helm/aidash/README.md#worker-spool)
for each worker Pod. Budget `3Gi` of ephemeral storage per replica with the
default `2Gi` spool and `64Mi` temporary directory. Under [ADR 0246](../adr/0246-worker-inference-streams-media-under-a-process-wide-memory-budget.md),
Step Admission also accounts for the process-wide working-memory budget
within the `1Gi` memory limit. The 64 slots remain an upper bound.

Provision using a NATS operator identity that can manage the exact activation stream
and durable. Runtime publishers require the exact subject, stream-info API, and
request/reply inbox access. Workers additionally require consumer-info and
`$JS.API.CONSUMER.MSG.NEXT.<stream>.workers-v1`, the exact consumer ACK subjects,
and their reply inboxes. Deny worker-pull and ACK subjects to server identities.
Do not grant runtime consumer deletion/management to repair mismatches. Use NATS
account isolation and explicit subject permissions; wildcard grants spanning other
Nodes violate this boundary. Production replication, account sizing, TLS, and
credential issuance are deployment responsibilities.

## Persistence and recovery

`run_activations` is an append-only obligation/disposition journal with independent
requested generations. Generations are allocated by a database sequence; gaps do
not imply settlement. Run/input, Task dependency completion, human response, approval,
operation completion, a created or delegated Task reaching a terminal or blocked
state, and core admission/ordering triggers append in the writer's transaction, including
compatible old writers. Ordering release notifies only the next nonterminal Run
after the head completes, preserving paused predecessors. Transaction visibility
gates retain existing obligations; publication retries and consumer redelivery resume
after release without appending notifications for unrelated Runs.
`activation::request_in` is also available for #70's
transactional recipient handoff. Trigger/function DDL is the documented SeaQuery
exception; runtime queries use SeaQuery. No recipient selection is performed here.

A message references protocol, Node, Run, activation ID, and generation. A worker
reloads state under the visibility gate and commits either a named Run lease or a
recorded terminal/superseded/deferred disposition before ACK. New input is never
marked observed by settling scheduling responsibility. Independent future deadlines
and newer inputs retain independent rows. External effects continue through the
existing execution authority, lease fencing, and replay-safety checks.

Publish claims expire after five seconds. Uncertain publish retries retain the same
`Nats-Msg-Id`; a replacement message increments the durable publication epoch.
The indexed 250-ms due scheduler handles wake/retry/approval/owner-expiry deadlines.

A row has at most one live message in the stream ([ADR 0167](../adr/0167-the-activation-stream-holds-one-message-per-unsettled-activation.md)).
The publish ack's stream sequence and the stream's creation time are stored on the row.
The publisher reads the stream right after connecting and every 30 seconds; a published,
unclaimed row is sent again only when the stream's first sequence has passed its message
(consumed, expired or purged) or the stream was created again. A read that fails or takes
longer than two seconds is skipped, and no message counts as lost until a read succeeds.
Broker expiry or storage loss therefore never settles an obligation, and recovery
delivers the Run while a message is missing.

Before choosing rows to send, the publisher settles due rows that a claim would settle
without work: the Run is gone (`run_removed`), has ended (`terminal`), or a later row
carries a newer transition (`newer_transition`). It reads the Run without locking it.

The stream has no byte or age limit, so its size follows the number of unsettled rows.
`manage activation-provision` lifts the limits of a stream created before #1203 in place,
keeping its messages and consumer; the runtime refuses a stream that still has a byte or
age limit and stays in recovery until it is provisioned.

Workers perform startup recovery and bounded broad recovery every five seconds,
or every second during known transport loss. Connection attempts run separately,
with a five-second deadline and exponential backoff from 500 ms to five seconds
including jitter. A dead owner's existing 30-second lease must expire first.
An operation wait is due on completion, newer input, or its ceiling. A thread
wait is due on newer input, a relevant Task event after its durable cursor, or its
ceiling; Task events are coalesced for two seconds. A remote Home is checked every
15 seconds without invoking the model. Its fixed-size terminal fingerprint reports a
change without listing Tasks; the Agent uses `workspace_observe` for details. Paused
Runs are not leased until resumed.
Compatible schema is retained on binary rollback. Before enabling incompatible
future Run semantics, stop incompatible old workers; a notification is not a
compatibility upgrade mechanism.

Native Run steps require a Cache Salt Key on the executing Node. A Node with
`core.secret_key` derives a version 1 key by default. A stored Run with a
retired rendering pin fails with `PROJECTION_RETIRED` on its next step.
[Context Projection](../features/context-projection.md) describes key rotation.

### Persisted-state capabilities

Persisted Run state that older workers cannot decode (new `deny_unknown_fields`
fields, new wait reasons) is gated at lease time instead of relying on whoever runs the Deployment
to stop old workers first. Each build advertises the `PersistedCapability` values it
can load (`PersistedCapability::supported()`); the state a Run persists derives
which of them it needs, and `encode` stores that as a `requires` array in the
`pending` envelope beside the state. The key is omitted when empty, so Runs that need
nothing keep the legacy bytes and stay claimable by every worker.

`event_wait` covers operation and thread waits, a woken result awaiting
delivery, and the retained thread event cursor and remote Task snapshot.

`external_agent_allowance_wait` covers an External Agent delegation whose
provider reported an exhausted subscription allowance. The Run can wake on
new input or when the shared outage of its External Agent account ends (ADR 0252).
Without such an outage it wakes on the reported reset. It resumes with the existing
receipt and never sends the exchange again.

`profile_hold_wait` covers an External Agent seat whose Run waits for a sign-in, an
API key or a subscription allowance of its account (ADR 0252). The account's hold
outlives the Run. The Run wakes when its own subscription to that hold is resolved,
also when somebody declines the hold. Roll out every worker before a Topology with an
External Agent seat is applied.

`outage_wait` covers a Run in an Outage Wait (ADR 0129): the `outage` wait reason and
`RecoveryState.outage`, which keeps when the outage began across wake-ups so that the
24-hour bound counts from the first failure. Roll out every worker before an outage
can put a Run in this wait.

`outage_retry_state` is required while the Outage Wait tracks exhausted short
retries for a semantic or service outage (#1034). A worker that only supports
`outage_wait` can still load waits written before this field was added. New
workers carry the field through the resumed step until it makes progress.

`unassigned_abandonment` covers a saved completion that names the Unassigned Tasks
it abandons (#772). A cancel settles that completion with exactly those Tasks.

`main_inference` binds a main provider request to its attempt and inbox watermark.
If a worker cannot commit the response, its replacement checks the usage record
even after orphan cleanup closes the stream. A billed response or an uncertain
outcome with unchanged input pauses for an operator decision. A new message supersedes that response.
Explicitly resuming the paused Run may incur a second charge.

`public_skill_rendering` is required once a provider has seen a Run's Skill source
envelopes without their integrity pins (#2014). The worker saves
`RecoveryState.public_skill_rendering` with `execution.skill_rendering_pinned`, keeping
its lease, before the first main or summary request that carries such an envelope.
The marker stays for the rest of the Run. An older worker cannot read the newer cache
witness, so it sees an evidence gap. It would then render the pinned envelopes and put
the pins back on the wire. Under a rollback, these Runs therefore wait as
`capable_worker` and are not resumed in the old format (ADR 0203 rollout and rollback).
Runs that never sent a Skill envelope carry no requirement. A Run whose witness
predates #2014 is rebuilt once by the new worker, which then writes this marker.

- Run leasing (`candidates`, hence notification claims, recovery scans and startup
  recovery) excludes uncancelled Runs whose `requires` is a list of names not covered by
  the worker's capabilities, using the envelope only; the state is not decoded. Such a Run
  is not stuck, repaired or failed, and burns no recovery attempt. Inspection reports
  `lease_wait: {"reason":"capable_worker","capabilities":[...]}` while no live lease holds
  it, `aidash_activation_capability_skips_total` counts skips (each recovery scan adds
  the Runs its candidate query hid), and a notification that reaches an incapable
  worker is deferred five seconds. The Run is claimed by the next recovery scan (at
  most five seconds) or redelivery of a capable worker. A malformed `requires` (not a
  list of strings) is not filtered, so decoding rejects it and the Run is repaired.
- Decoding recomputes the requirement from the state; a stored requirement that falls
  short of it is a corrupt Run. A stored requirement larger than the derived one is
  accepted (it only keeps old workers away) and is dropped on the next save.
- A `deny_unknown_fields` or unknown-variant failure, or a `state_version` above the
  one this build writes, is reported as `UnsupportedState` (a capability mismatch),
  never as `Invalid`. Leasing leaves such a Run for a newer worker instead of repairing
  it into failure delivery, and a notification for it is deferred five seconds as above.
- A cancelled Run is never gated, because cancellation needs no state. A worker that
  cannot load the state takes a repair lease and replaces the state with cancellation
  delivery, which finishes the Run and its Task from metadata alone. This records no
  error and no `execution.invalid_state` event, and inspection reports no `lease_wait`.

To add a capability when a change adds persisted state that older workers reject:

1. Add a variant to `PersistedCapability` (`crates/aidash-domain/src/run_state/capability.rs`)
   with its `name()` and list it in `ALL`.
2. Declare it where the state is derived: `ToolCallState::required_capabilities` (or add the
   equivalent for another state type and reach it from `RunState::tool_states`). Derive it
   only from the new field being present, so state written before the change keeps its
   requirement and stays loadable by old workers.
3. Add a rollout test: an old worker (`capabilities: &[]`) never claims the Run, a capable
   one does.

The gate only protects against workers built with it. An older worker cannot honor
`requires`: its strict decoder rejects the key and repairs the Run into failure delivery.
Tool Batch admission (#119), the first capability-requiring state, ships in the same build
as the gate (#198), and no Aidash release predates it; development builds between #187 and
the gate are not supported beside it. Stage the rollout with the process ceiling: keep
`AIDASH_TOOL_PARALLELISM` at its default of 1 on every worker until every worker runs the
gate build, and only then raise it. A worker at 1 never admits a Tool Batch, so it writes no
`requires`. Rolling back below the gate build while such Runs exist stalls or fails them
exactly as the Projection Version note above describes.

Degraded context (#234, ADR 0059) is the second capability, `degraded_context`. It is
derived from `RecoveryState`, not from the state: a Run requires it once a step ran with
Degraded context, and keeps it for as long as that record is kept. Since ADR 0129,
`workspace_retrieval` sources degrade by default (`on_unavailable: degrade`), so roll out
every worker before Agents run on this build.

Early Unassigned Task abandonments (#818) require `early_unassigned_abandonment` while
`RecoveryState.early_abandoned_tasks` is present. This keeps older workers from leasing a Run
whose final answer must name Tasks abandoned before the parent finished.

Agent Plugin logical MCP calls (#414) require `mcp_call_state` while a
`ToolCallState.mcp` checkpoint exists, including through human, approval and
reconciliation waits. A recovered capable worker reuses journaled wire results;
unknown sent requests go to reconciliation. Modern human waits release the lease,
while legacy in-session waits retain it. Deploy the new API servers and workers
before allowing plugin client inputs: `MCP_ELICITATION` is also a new stored human
request kind that old API binaries cannot decode. A rollback keeps the migrated
schema and needs a capable worker for outstanding MCP checkpoints; reversing the
human-request migration requires that no MCP elicitation rows remain.

Sent MCP rounds (#503) additionally require `mcp_sent_round` while their exact
invocation identity is retained in `ToolCallState.mcp.sent`. This requirement
continues through a live callback's form or Sampling approval wait and its
reconciliation wait. An older worker that understands only `mcp_call_state`
cannot claim these Runs. A recovered capable worker reconciles the retained send
before processing callback input; a human answer cannot authorize an automatic
replay or a new continuation. Checkpoints without a retained send keep their
existing `mcp_call_state` requirement.

On shutdown, stop new pulls/claims and drain the current step. Do not clear a lease
while an external effect might still run. Never delete the durable on shutdown.
`activation_quarantine` stores only a digest, bounded reason, sequence, and time;
persistence precedes TERM and arbitrary payloads are not retained.

## Diagnostics and verification

Private metrics include `aidash_activation_mode{mode=...}` with `recovering`,
`event_driven`, `fallback`, or `stopping`; claims by `notification`/`recovery`;
publish/ACK/defer/quarantine counts; oldest due age; and last successful recovery
scan time. `aidash_activation_publish_errors_total{reason}` separates `backpressured`
(the broker refused storage), `timeout` and `unavailable`. Each stream read sets
`aidash_activation_stream_messages`, `aidash_activation_stream_bytes`,
`aidash_activation_oldest_message_age_seconds` and, in consuming processes,
`aidash_activation_consumer_pending`. `aidash_activation_settled_before_publish_total`
counts rows settled without a message.

Event delivery has stalled when `aidash_activation_oldest_message_age_seconds` keeps
rising, or when `aidash_activation_claims_total{source="recovery"}` grows while
`{source="notification"}` does not. Runs still finish through recovery, more slowly.
A stream filled by a build from before #1203 can be cleared with
`nats stream purge <stream> -f` (the stream name is printed by `activation-provision`).
PostgreSQL holds every obligation, so purging loses nothing; the publisher sends one
message for each unsettled row again. Mode readiness is distinct from observed publication/consumption
progress. Logs correlate committed claims with activation generation and worker
PID. Do not use successful broker connection as execution proof.

Run `bash scripts/test-worker-activation.sh` for real PostgreSQL/JetStream,
separate executable processes, scripted inference, and raw causal timings. The
runner records Git SHA, dirty patch hash, new-file hashes, commands, exit status,
PIDs, and per-sample upper-bound admission-to-lease timings under
`target/activation-evidence/`. This is component evidence, not production scale or
#70 end-to-end routing evidence. Broader regressions use `scripts/test-rust.sh`;
cluster deployments use `scripts/test-cluster.sh kubernetes`.

Only with `AIDASH_ENV=test`, `AIDASH_ACTIVATION_TEST_RECOVERY_MS` can delay recovery
up to 60 seconds, `AIDASH_ACTIVATION_TEST_STATUS_MS` can shorten the 30-second stream
read interval, and `AIDASH_ACTIVATION_TEST_PAUSE_FILE` can suppress consumption
while that file exists. `AIDASH_ACTIVATION_TEST_AFTER_ACK_PAUSE_FILE` pauses a claimed step after ACK
and before execution for the crash/lease-expiry test. These fault controls leave
publishers and durable state active. They are rejected outside an explicitly identified test environment.

See [verification evidence and remaining acceptance gaps](worker-activation-verification.md)
for the exact exercised scenarios and source identity.
