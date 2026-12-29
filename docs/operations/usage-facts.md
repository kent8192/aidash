# Retained usage facts

## Workspace and Task spending

Read `GET /api/workspaces/{ws}/usage` for Workspace usage. The monthly
Workspace Budget covers all Runs, including replacements, Duty work, and
Goal judgment. A Task can set a lower limit. Before dispatch, reserve the
estimated maximum against both applicable limits and retain headroom for
judgment. Settle actual usage against the original attempt. Release unused
funds only after the outcome is known. A Work Claim expiring does not
release a reservation.

Dreaming uses the same Workspace Budget. Defer it if funds or a permitted
model Connection are unavailable. The completed Task stays closed.
An exhausted limit cannot complete a Task.

## Allocation and storage receipts

Cloud and Dedicated retain complete Pod allocation receipts independently of Run,
operation, and Workspace access. The allocation UUID is the actual provider
Pod UID, covering the complete provider start-to-stop lifetime. Command completion,
Run completion and a deletion request are not stop evidence; a recreated Pod has
a new UID. An allocation UUID and its canonical receipt digest identify one
immutable Workspace/start/end payload. An identical retry reuses the committed facts; a conflicting payload fails and is not acknowledged to the
runner. Entirely exempt and uncovered allocations still retain their raw receipt.

Authoritative boundaries and durations are nonnegative signed 64-bit Unix epoch
nanoseconds. Inputs outside that exact range, leap-second timestamps, nonpositive
intervals, future evidence and invalid digests are rejected rather than rounded.
The database wall clock is read after lifecycle and capacity locks. SQL timestamp
columns are explicit microsecond projections; they do not determine attribution.

Each allocation is frozen as a complete half-open partition. Recorded Workspace
Deletion spans are unioned before exemption is subtracted. Remaining time is
split by durable account coverage, retaining both the coverage UUID and account.
Missing coverage within known history is explicit `uncovered` time. Overlapping
or contradictory history rejects intake; current attachments never supply a
historical account.

Storage retains the original point and its frozen covered, uncovered or exempt
attribution at `sampled_at`. The first accepted sample for a Workspace's UTC day is
immutable across replicas and retries, including zero bytes. A point exactly at
an account move belongs to the successor coverage interval. Exempt source samples
are retained but excluded from the existing billable usage projection.

Retained files remain in the active Workspace's storage meter until physical
purge, according to the Offering; the whole-Workspace deletion exemption still
applies. Daily sampling explicitly includes zero bytes after physical purge so a
previous nonzero sample cannot become perpetual usage.

## Account-period queries

Cloud account owners can use their existing authenticated account boundary:

```text
GET /api/billing/accounts/<uuid>/usage?starts_at=2026-10-01T00:00:00Z&ends_at=2026-11-01T00:00:00Z
```

Both RFC3339 endpoints are required; the period is positive and half-open. The
response contains historical covered segments clipped exactly to the period and
samples whose original point falls inside it. `pod_nanos` and segment `nanos` are
decimal strings so JSON clients preserve integers beyond JavaScript's exact
numeric range. Segment and sample timestamps preserve nanoseconds. Another
account's owner receives no access to these facts.

Dedicated keeps its existing Deployment Administrator usage JSON/CSV without
Cloud account routes. Those reports retain the stopped-UTC-day contract: precise
Workspace totals are projected to milliseconds at the query edge and then to the
existing seconds representation. Account-period facts do not infer a currency,
price, subscription anchor, processor export, invoice or credit model.

## Cost, interruption and recovery disclosure

For bring-your-own-key inference, the account holder pays the provider
directly. Aidash meters execution, storage, and Egress traffic. Distinguish
measured usage from estimates and unavailable cost evidence. Report a
missing cost as unknown. Compare receipts with the provider invoice
before drawing conclusions about the final charge.

A cancellation request is not physical stop proof. Where pause or cancellation
is supported, it does not reverse dispatched external effects or provider charges
already incurred. Execution allocation time follows the actual provider
start-to-stop lifetime, including time after Run completion. Retained files
remain metered until physical purge under the Offering's rules, subject to the
whole-Workspace deletion exemption above. This establishes no universal pause,
hard provider spending cap or automatic refund.

If a Connection expires or a limit blocks work, keep delivered results
available to authorized readers. Report the failure without revealing
secret values. Recheck access and spending limits before resuming.
[Reconcile unknown outcomes](egress.md#reconcile-an-unknown-outcome)
before any retry. Track failed and interrupted attempts alongside completed
attempts. See [Stripe sandbox acceptance](stripe-billing.md) for payment
checks.

## Lifecycle and retention

Keep the allocation, account coverage, and usage samples needed for
settlement separate from Workspace credentials. On deletion, purge
Workspace secrets. Reconcile late receipts against the recorded coverage
at the time of use. Never substitute a current account for a missing
historical one.

Retention takes the history boundary exclusively before pruning. Dependent
segments expire before their raw parents; referenced coverage and accounts remain
while facts are retained. Open coverage is never closed by an invented purge or
detach timestamp. The retained-history floor itself is permanent and advances in
the same transaction as pruning.

New evidence must begin at or after both Workspace creation and the retained
history floor. An older or straddling receipt fails as unavailable history rather
than partially billing or inventing uncovered time; preserve the provider receipt
for manual reconciliation. An identical retained receipt remains replayable
without recomputing its frozen attribution. Never invent a missing digest or coverage interval.

## Egress gateway traffic

Set `egress_sent_nanocredits_per_gib` and
`egress_received_nanocredits_per_gib` in `[deployment]` to price a GiB in
billionths of a US dollar. The defaults are 200,000,000 and 60,000,000
nanocredits ($0.20 and $0.06). The gateway records forwarded bytes and their
cost per Workspace and UTC day in `egress_usage_daily`. Replay uses the same
cumulative checkpoints as the gateway, and unused Host reservations contribute
zero cost. Attribute traffic to its originating Run, Task, and Workspace.
A limit stops new paid work. Keep receipts for reconciliation after a Run
ends.

For the two-week observation, retain the `egress_run_hour_sample` and
`egress_similar_sent_transfer` log events and the associated Prometheus
samples for 14 days in the Deployment's telemetry backend. Sum `sent_bytes`
over the first event by `run` and `utc_hour`. The second event identifies a
completed Host connection whose sent byte count is within one percent of
another completed connection from the same Run to that host in the previous
14 days. CONNECT exposes aggregate tunnel bytes, so the comparison uses the
connection, including its protocol overhead. The gateway also exports
`aidash_egress_observed_sent_bytes_total`,
`aidash_egress_observed_transfer_sent_bytes` and
`aidash_egress_observed_similar_transfers_total`. These metrics carry no Run or
host labels.
