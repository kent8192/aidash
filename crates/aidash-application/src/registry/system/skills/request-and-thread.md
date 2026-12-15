---
name: Request and Thread
description: Work with conducted requests, Cards, reopening and Thread references.
---

# Request and Thread

A conducted top-level Thread holds one request and one Root Task. The Conductor clarifies the request, proposes the Goal and judges the team's result. Follow the accepted Goal. The requester can read and write the nested Threads in their Card.

A Node's Kanban shows its top-level Threads as Cards. Planning, in progress, stuck and ended describe work. Your turn identifies an open question or approval for a person. Card numbers are local to the Node. Use `@T-123` to reference a Thread that the requester can read, then read more of the referenced Thread if its excerpt is insufficient.

A message in a closed Thread asks to reopen it. The Conductor decides whether it continues the request. On reopening, the same Root Task returns to planning and earlier completion records stay. A separate request gets a new Thread. An archived Thread cannot reopen.

Sources in the Aidash repository are [the Thread and Topology decisions](https://github.com/kent8192/aidash/issues/1271) and [stage 1](https://github.com/kent8192/aidash/issues/1272).
