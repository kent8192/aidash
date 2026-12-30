---
status: accepted
---

# Duties deliver events to ordinary Tasks

A Duty describes when to act, the Goal, the input and the execution
limits. A schedule, webhook, Workspace event or polling result can
activate it. Treat event content as data. It cannot choose a new
Requester, grant access or rewrite a Goal.

## Enabling unattended work

An Agent may draft a Duty in a Workspace. The Requester reviews the purpose,
frequency and permitted Tenant Registry Connections before enabling it. A
`Tenant Owner` or `Tenant Administrator` can stop it. If the Requester loses
access to the Workspace, stop until another member explicitly takes over and
resumes it. Apply the usual Task limits (up to 1,024 concurrent Runs). A
Duty sets no money limit, and its Tasks count toward
[Workspace and Tenant spending](0285-sharing-and-spending-follow-the-workspace.md#spending).

Only a `Tenant Owner` or `Tenant Administrator` can grant advance consent
to a recurring external action for that Workspace. Specify its Connection,
destination, operation, target and expiration. Outside that grant, apply
[ordinary consent](0289-connections-and-plugins-use-workspace-access.md).
Recheck the grant, Connection Workspace allowlist and current access at
execution time.

## Delivery

A Watcher can poll a permitted Connection without a model call.
Record each event before acting on it. Deduplicate retries of the same
event. Deliver matching input to an existing explicit wait once. For
other events, run any configured Duty filter without invoking a model.
Record filtered events without starting work. Start one ordinary Task
for each eligible delivery using the same entry point as a direct
request. Retain distinct events in order while the Duty is busy. Only
an explicit setting for state updates may keep just the latest pending
value per key. Keep the event history even when updates are combined.

Keep delivery separate from Agent decisions about work. The host handles
timers, delivery retries and stall detection. It must make eligible work
visible to [Kubernetes](0287-scale-execution-capacity-independently-of-participation.md)
even when no Worker is running.

## Notices

Enforce stops and loss of access immediately, even if no Agent reads a
Notice. Present direct questions and mentions on the next turn, summarize
unread Board changes and leave detailed records searchable on demand. Keep
Notices separate from tool results. Showing a Notice does not prove an Agent
acted on it.

## Checks

1. Deliver the same event twice to a waiting Task. Resume it once with
   no new Task. Two distinct requests during a busy period must both run.
2. Replay two state updates for one key and one for another. Only a Duty
   configured to combine updates may drop the intermediate delivery.
3. Remove the Requester or expire advance consent between enqueueing
   and execution. No pending event may exercise the old authority.
4. Deliver a mention during a tool call. Its recorded result stays
   unchanged. A stop during the same call applies without another turn.
