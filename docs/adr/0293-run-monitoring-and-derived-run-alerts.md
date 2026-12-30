---
status: accepted
---

# Run monitoring and derived Run Alerts

Builds on the `Run Activity` record of
[ADR 0291](0291-unified-agents-and-shared-context-over-acp.md) and the
telemetry path of [ADR 0195](0195-telemetry-leaves-through-otlp.md).

A Run that hangs on a model reply looks like a busy one until somebody opens
it. The Requester has to learn from Aidash that a Run is in trouble, see
what it did and act on that Run without stopping the whole Task.

## Decisions

### 1. A `Monitoring` screen inside Aidash

Give each Workspace a `Monitoring` screen that covers the last 6 hours by
default and refreshes every 10 seconds. Everyone with access to the
Workspace can read it. Refuse the credentials of Runs and scripts. Show five
panels from top to bottom:

1. Current `Run Alert`s.
2. Run states over time.
3. Model reply time, as the median (p50) and the 95th percentile (p95).
4. Failure rate per tool. A shell command with a non-zero exit code counts
   as a failure.
5. Token and credit usage.

Selecting an alert or a peak in a chart opens the execution history of the
Run behind it.

A Run row holds only its current phase, so record every phase change in
`run_phase_transitions` for the second panel. That panel has no data from
before the recording began, and the screen says when it began.

### 2. Aggregate metrics over the existing OTLP path

Export the same measurements as aggregate metrics through the OTLP path of
ADR 0195. Keep their labels to small fixed sets of values. No label
identifies a Run. Each active Worker sets the deployment-wide active Run and
`Run Alert` gauges, so metric queries take the maximum across Workers rather
than the sum, and gauges do not advance while zero Workers run. The screen
reads Aidash's own records, so it also works with zero Workers and in a
Deployment that exports no telemetry.

### 3. `Run Alert` is derived on read

Work out the alerts from Workspace state each time a person reads the Inbox
or the `Monitoring` screen, as the Inbox already does for its other items.
An alert therefore appears even when no Worker is running. The only thing
stored about an alert is a person's acknowledgement of one episode.

A Run that has not ended has an alert while one of these five conditions
holds:

1. **Overdue model reply.** A model call has had no reply for at least 5
   minutes. In a check of 18 Runs on 2026-12-30, this limit matched all 9
   stuck calls and none of the 654 finished ones.
2. **Overdue wait.** The Run has waited for at least 5 minutes for something
   other than a person. A wait for a free Worker Slot counts. These waits do
   not count:
   - a question to a person
   - a consent or another decision a person makes about an operation
   - a retry timer
   - a model reply, which the first condition covers
   - a `Ready` Run held back by the Task's own `max_concurrency`
3. **No progress.** The Run has been `Running` for at least 15 minutes
   without progress. The Run itself receives its stall warning `Notice`
   after the same time.
4. **Repeated call.** The Run made the same tool call and got the same
   result 3 times in a row.
5. **Consecutive failures.** 3 tool calls in a row failed, including shell
   commands with a non-zero exit code.

While a Task is open, show its alerts in the Inbox of the Requester and of
the Tenant Owners and Tenant Administrators with access to the Workspace.
Combine them into one item per `(run_id, kind)`. An item closes by itself
once its condition no longer holds.

### 4. People act on one Run

Whoever may stop the Task may act on one of its Runs while the Task is open:
the Requester, a Tenant Owner or a Tenant Administrator. Everyone else with
access to the Workspace sees the alerts on the `Monitoring` screen without
the actions.

- **Stop this Run.** End that Run alone and release its Work Claims. Its
  published Artifacts stay. If it was the last active `Participant`, the
  Task continues as after any departure, with a pending judgment, a Review
  round or a question to the Requester.
- **Redo.** Stop a `Participant` Run and start a fresh `Participant` Run of
  the same Agent version. The new Run receives neither the conversation nor
  the Scratch Space of the old one. Stopping and starting is one step, so
  redoing the last `Participant` starts no Review round. Refuse a Run that
  has already ended, so a second click cannot start a second replacement.
  `GoalJudge` and `Dreaming` Runs cannot be redone.
- **Ask.** Put a question to the Run in the Task conversation.
- **Acknowledge.** Mark the current episode as seen. It leaves the Inbox and
  stays on the `Monitoring` screen, marked as acknowledged. If the condition
  clears and returns, a new episode raises the alert again.

### 5. No new automatic intervention

An alert never stops or changes a Run. The existing stall rule remains the
only automatic step. If a `Running` Run makes no progress for 10 minutes
after its stall warning, Aidash retires it and reclaims its Slot.

## Considered options

- **Let a Worker detect and store alerts.** With no Worker running, nothing
  would evaluate the conditions, and a wait for a free Worker Slot is one of
  them. Stored alerts would also need their own cleanup after recovery.
- **Export one metric series per Run.** One Task can have up to 1,024 active
  Runs, and every new Run would add series that nobody reads after it ends.
  `Run Activity` already holds the detail of each Run.
- **Embed Grafana in an iframe or ship Grafana dashboards.** Every
  Deployment would need a Collector, a metrics store and Grafana before
  anyone could see an alert. Grafana would also need its own copy of the
  Workspace access rules. An operator can still build dashboards from the
  aggregate metrics.
- **Stop a Run automatically when it raises an alert.** A slow model or a
  long build can meet a condition without being broken, and ending the Run
  discards its Scratch Space. A person decides.
- **Raise an alert for unusual token usage.** In the same check of 18 Runs,
  a limit of three times the median matched 7 of them. The usage panel shows
  the peaks instead.

## Consequences

- Nothing pushes an alert. A person sees it when a client next reads the
  Inbox or the `Monitoring` screen.
- Reading the Inbox costs more, because it evaluates the Runs of every open
  Task the person may act on.

## Checks

1. Stop every Worker while one Run has a model call without a reply and
   another Run is `Ready`. After 5 minutes, verify one Inbox item for each
   and the same alerts on the `Monitoring` screen.
2. Keep Runs waiting for a question, a consent, a retry timer and
   the Task's `max_concurrency` for more than 5 minutes. Verify that none of
   them raises an alert.
3. Repeat an identical tool call with the same result 3 times, and let 3
   shell commands in a row exit with a non-zero code. Verify both alerts,
   then let the Run recover and verify that the Inbox items close without
   anyone acting.
4. Acknowledge an alert and verify that it leaves the Inbox. Let the
   condition clear and return, and verify a new Inbox item.
5. Stop the last active `Participant` and verify that the Task goes on to a
   Review round or asks the Requester. Redo a `Participant` twice in quick
   succession and verify one replacement. Verify that redoing a `GoalJudge`
   Run is refused.
6. Read the `Monitoring` screen as a Tenant Member who did not request the
   Task. Verify that the alerts are visible and that stop, redo and
   acknowledge are refused. Verify that a Run credential and a Script
   credential cannot read the screen.
7. Read the exported metrics and verify that no label contains a Run ID.
