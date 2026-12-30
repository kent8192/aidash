# Spending and token usage

Aidash records what each model call used and shows the totals. It sets no
money limit on a Tenant, a [Workspace](workspaces.md), a
[Task](shared-tasks.md), or a [Duty](duties.md). It reserves no money before
a call, and no Run waits for money.

## Set a spending limit

Set the limit in the provider account that issued the API key. Every
Workspace that can use the key's [Connection](connections-and-plugins.md)
spends from that account. A personal subscription follows the limits of its
plan.

Inside Aidash, the limits on concurrent Runs, judgment attempts, review
rounds, and Slots bound the work. You can stop a Task at any time.

## What counts

Aidash writes down an Inference attempt before each model call leaves. The
attempt belongs to the Run that made the call. Calls by replacement
participants, the [Goal Judge](goals.md), and Dreaming all count. Dreaming
counts for the Workspace and the Tenant, and not for the completed Task.

The provider's receipt settles the reported cost and token usage once
against the original attempt. A repeated receipt changes nothing. A late
receipt still counts after the Run ends, a Worker loses its lease, or a
[Work Claim](shared-tasks.md#work-claims) expires.

For example, one Run sends a request and a second Run takes over the work.
When the receipt arrives, the charge appears once, under the first attempt.
It counts in the UTC month in which that attempt began.

## Known, included, and unknown costs

Each attempt has a `payment` value that says how the call is paid for.

| `payment`     | Meaning                                                                          | How it counts                                                                                                                              |
| ------------- | -------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `metered`     | The provider charges the key of a Connection for the call.                       | A reported cost adds to `spent_nanocredits`. A call adds one to `unknown_cost_calls` if its receipt reports no cost or its reply was lost. |
| `included`    | A subscription covers the call, or the model endpoint needs no key.              | The call adds one to `included_calls`. Aidash shows **Included in plan**.                                                                  |
| `per_request` | The row is a turn of an External Agent whose model requests have their own rows. | The turn adds no cost, so nothing counts twice.                                                                                            |

Aidash shows **Unknown** for a metered call in either of these cases:

- The receipt arrived but reported no cost.
- The reply was lost, so the attempt's `state` is `unknown`. The provider may
  still have charged for the call.

When `unknown_cost_calls` is above zero, the real cost can be higher than
`spent_nanocredits`. Compare the total with the provider's invoice.

## Read the totals

`GET /api/workspaces/{ws}/usage` returns the current month for the
Workspace, a total for each Task, and this month's attempts. A Task total
covers the whole Task, even if it began in an earlier month.
`GET /api/tenants/{id}` returns the current month for the whole Tenant in
`usage_summary`.

Every total has the same fields. One credit is 1,000,000,000 nanocredits.

```json
{
  "spent_nanocredits": 1250000000,
  "unknown_cost_calls": 1,
  "included_calls": 12,
  "input_tokens": 482000,
  "output_tokens": 36500
}
```
