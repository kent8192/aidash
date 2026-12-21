---
status: accepted
---

# Unified keyed Asks

Decided on 2026-12-20 for [#2014](https://github.com/kent8192/aidash/issues/2014)
and [#2011](https://github.com/kent8192/aidash/issues/2011). This amends
[ADR 0212](0212-verifying-an-answered-ask-after-delivery.md).

## Decision

The host assigns each Ask a request ID at admission. Scope the operation
key to the issuing Run and return the same ID on retry. Record the ID in
the Subnode Journal alongside the raw body or in the item's progress.
Replay reads that value and never generates one. A Correction opens a fresh
address and records its link to the previous Ask.

Compare raw bodies when detecting repeated sends. Each Piece carries its
origin through a Pass, a queue settlement and a Topology migration. Only
the host renders a keyed Ask as `[request_id: <id>]\n<body>` for a Thread
or Notice. A header quoted in the body grants no return address. Handoffs
and historical plain Asks keep their original text.

A Participant may omit the ID only when exactly one logical reply target
is ready. Branches of the same Ask that rejoin share an address. A Handoff
and an Ask count separately. An explicit ID selects only its own Ask.
Reject stale, unknown and ambiguous targets before consuming work. When
the only ready target is a historical plain Ask, refuse a supplied ID and
tell the Participant to omit it. These rules govern admission. Replay
keeps the recorded outcome of a historical implicit return, which answered
every plain Ask and Handoff its holder held.

## Delivery and evidence

Bind the queue, item, request ID, Participant, Task, original Thread post
and delivery kind to the Run Input in the same transaction. Its Run,
message ID and input sequence identify the delivery even when the input
holds only a reference. Initial and Redeliver establish receipt for their
own Run. Reminder never does. Recheck authority before sending the original
post to a restarted Run.

Match an accepted reply on the pinned route by request ID, including after
forwarding. Discard replies after cancellation. Leave ambiguous or missing
legacy proof unverifiable under ADR 0212. Never reconstruct an address
from historical message content.

## Upgrade

1. Apply execution migration 0310. Deploy readers that accept missing IDs
   and nullable delivery records to every API, Worker and recovery process
   with `[deployment] keyed_asks_enabled = false` (the default). Keep the
   previous unkeyed Ask and legacy delivery writers during this phase.
2. Once every reader understands the new records, set
   `[deployment] keyed_asks_enabled = true` to enable keyed admissions and
   structured delivery writes together. Retain old tool pins and the dual
   readers. Never backfill IDs for previously delivered plain Asks.
