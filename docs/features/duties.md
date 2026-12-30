# Duties

A Duty defines a Goal, its input, execution limits, and when work should
start. A schedule, webhook, Workspace event, or poll can supply input.
The input cannot replace the Requester, change the Goal, or grant access.

## Activation

An Agent can draft a Duty. The Requester reviews its purpose, frequency, and
Connections before enabling it. A Duty has no money limit. Its Tasks count
toward the Workspace's [spending](budgets.md). The Owner can stop it. If the
Requester leaves the Workspace, activity stops until someone explicitly
takes over and resumes the Duty. A pending event cannot use the departed
Requester's access.

The Workspace API uses `/api/workspaces/{ws}/duties` to list or create
Duties. Append `/{id}/enable`, `/{id}/stop`, or `/{id}/takeover` to that
path for the corresponding `POST` request.

## Event delivery

1. A Watcher can poll a permitted [Connection](connections-and-plugins.md)
   without a model call. Aidash records the event before acting. A retry
   with the same Duty and external event key reuses that record.
2. If a Task explicitly waits for the event, Aidash delivers it once to
   that wait. No new Task starts.
3. Otherwise, Aidash runs any configured filter without a model call.
   Rejected events remain in the history. Each eligible delivery starts
   one ordinary [Task](shared-tasks.md) under the usual limits.

While a Duty is busy, distinct events wait in arrival order. For state
updates, `coalesce_by_key: true` keeps only the latest pending value per
key. This preserves the event history. For example, two pending status
changes for issue A and one for issue B produce two deliveries. Without
that setting, all three run.

## Advance consent

Only the Owner can grant advance consent for a recurring action at
`POST /api/workspaces/{ws}/duties/{id}/advance-consents`. The grant
specifies the Connection, destination, operation, target, and expiration.
Aidash checks the grant and current access when the action runs. Outside
the grant, [ordinary consent](connections-and-plugins.md#consent-for-one-call)
applies. Each action still uses one External Operation, even on delivery
retries.
