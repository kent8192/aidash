---
status: accepted
---

# Verifying an answered Ask after delivery

Amended by [ADR 0274](0274-retire-mandatory-evidence-gates-and-add-bounded-delivery-follow-ups.md). Recipients decide without Ask Evidence and can request a Delivery Follow-up.

In [#1606](https://github.com/kent8192/aidash/issues/1606), two OCR pages
passed Goal judgment and Fold and reached the Collector. It held both pages.
One submission cast doubt on a reply that Aidash had accepted. A Participant
can accurately report a failed attempt while another Participant successfully
answers the request.

## What the recipient can verify

Under [ADR 0209](deprecated/0209-each-work-queue-item-runs-its-own-internal-topology.md),
the host releases a result after judgment and Fold. Each Work Queue Delivery
has its own reference, even when a single notice contains several results.
This lets the recipient request Ask Evidence without discovering internal
request addresses or searching a private Thread.

Ask Evidence establishes that Aidash accepted a reply to a particular Ask.
It leaves three questions open. Does the submission match that reply? Did
the Reviewer read the image independently? Is the result correct?
The [Item Task's judge](https://github.com/kent8192/aidash/issues/1558)
assesses the combined result. The [caller's receipt after a wait](https://github.com/kent8192/aidash/issues/1586)
tells the caller which action succeeded. Neither establishes downstream
acceptance.

## Agent operations

Offer each operation only to authorized callers. Check their current
authority again when they use it.

| Operation               | Caller                             | Scope and effect                                                                                                   |
| ----------------------- | ---------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `queue_delivery_read`   | Recipient                          | Look up Ask Evidence, decision state and version for one delivery reference.                                       |
| `queue_delivery_decide` | Recipient                          | Accept, hold, reject or correct a decision for that delivery.                                                      |
| `queue_wave_read`       | Submitter or responsible Conductor | Use the queue and host-assigned wave ID to inspect deliveries, decisions and counts within the caller's authority. |

Bind the reference to the delivered result and its intended recipient.
Possessing a reference grants no authority to use it. Reading a wave
grants no access to the recipients' private exchanges.
These operations leave `work_return` and its Ask return address unchanged.

## Which reply belongs to the result

The host follows the recorded work through the item's pinned Topology to
link the exact delivered result and recipient to each relevant Ask and its
own accepted reply. An Ask ID quoted in submitted text establishes no link.
Keep multiple Asks distinct even when the requester and responder are the
same for each request.

Suppose a Reviewer answers the first Ask, then tries its closed address
again after receiving a second Ask. The host refuses the stale reply. Only
the successful return to the second address establishes that the second
Ask was answered. Choosing the latest event for that Reviewer could
attribute a reply to the wrong request.

Distinguish an explicit `work_return` from a Host Return. Both can answer an
Ask. A Host Return along a Pass cannot establish that an Ask was answered.

| What changed                                                | Which evidence applies                                                                        |
| ----------------------------------------------------------- | --------------------------------------------------------------------------------------------- |
| The same work resumes after an infrastructure failure.      | Keep its accepted replies.                                                                    |
| A Goal judgment of `not_yet` leads to a revised submission. | Keep the old replies in history. They establish only what was answered for the earlier draft. |
| A Back Pass starts corrective work.                         | Use the Asks associated with the new work.                                                    |
| A reply arrives after cancellation.                         | Discard it under ADR 0209.                                                                    |

## Access at the time of verification

The Node holding the evidence checks the recipient's current authority on
every lookup, including requests from another Node. Neither the reference
nor delegation grants access to the exchange. Disclose only the routing
facts the recipient may see. Keep reply text, private transcripts and
unrelated Participants out of the response.

For an authorized delivery lookup, report each permitted evidence check
separately. Never enumerate hidden requests or reveal their count.

| Outcome        | What the recipient can conclude                                                                                                            |
| -------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `verified`     | The host matched the Ask to an accepted reply for this result. Identify the Ask, responder and return method only to the extent permitted. |
| `absent`       | Complete, authorized records establish that no matching reply exists. For example, the Reader skipped an optional Ask.                     |
| `unverifiable` | Authority, connectivity, incomplete records or an ambiguous link prevent a conclusion. The recipient can try again.                        |

Never infer absence from a filtered or truncated history. Do not reveal
whether a hidden exchange exists. Revocation leaves a previous decision
intact and applies to every subsequent lookup. The usual Read Recheck
still applies.

## Who decides whether to accept a result

A Collector is a Participant gathering results. All declared downstream
recipients can make a Recipient Decision, including recipients in another
Work Queue or on another Node. The same rules apply without a special
Collector role.

Each recipient may decide independently. If a translation team accepts a
page and an archive team holds it, each decision belongs to its own delivery.
Aidash preserves the original result and the decision history across restarts.

| Recipient's action             | State     | Counts as accepted |
| ------------------------------ | --------- | ------------------ |
| Has made no decision           | Undecided | No                 |
| Explicitly defers the decision | On hold   | No                 |
| Accepts the result             | Accepted  | Yes                |
| Rejects the result             | Rejected  | No                 |

A recipient may accept a result it has independently checked even when
Ask Evidence is unavailable. If a Goal explicitly requires that evidence,
acceptance alone cannot satisfy the requirement.

Record a structured reason for a Delivery Hold or rejection. Examples
include an unconfirmed reply, lack of access to evidence, missing output,
conflicting content and a need for human review. The recipient may add an
explanation. Show the submitter only the reason and text it may read.
An explanation must never expose a private exchange.

Only the recipient can resolve a Delivery Hold by accepting or rejecting the
result. The submitter and Conductor cannot decide on its behalf. The same
recipient may explicitly correct a previous acceptance or rejection. Retain
the previous decision, the correction and its reason. Count the latest
decision once. These changes never repeat delivery, Fold or a completed
Goal judgment.

Use the decision version the recipient read to guard each change. If a
reply to a successful operation is lost, retrying that same operation
returns its original outcome without another history entry, count change
or notification. Reject a new change based on a stale version. The
recipient must read the current decision before trying a new change.

## Wave completion and acceptance counts

Keep ADR 0209's manifest routing and return the manifest when all items
in the wave reach a terminal state. A hold occupies no item slot. The
submitter can still check decisions and outstanding holds after receiving
the manifest.

A Goal evaluated after delivery may name the recipients whose acceptance
it requires. A recipient who has received nothing cannot satisfy it.
Requiring acceptance in the sending Item Task's own Goal would create a
cycle. The item must meet that Goal before the recipient can receive it.

Count deliveries per result and recipient. Count an item once when all its
declared recipients have accepted their results. Report the count for a
Goal's selected recipients separately. For example, each of 100 completed
pages reaches both a translator and an archivist. The translator accepts
all 100. The archivist accepts 95 and holds five.

| Measure                           | Count |
| --------------------------------- | ----: |
| Completed items                   |   100 |
| Deliveries                        |   200 |
| Accepted deliveries               |   195 |
| Items accepted by both recipients |    95 |

A Goal requiring only the translator's acceptance can count 100 pages.
If the archivist later accepts the remaining five, the count for both
recipients rises to 100. The wave still has 100 completed items.

## Notifications and recovery

| How the work entered the queue | Who follows up on holds                                  |
| ------------------------------ | -------------------------------------------------------- |
| `queue_enqueue`                | The submitter of that wave, including a final submission |
| Initial `source`               | The Conductor                                            |
| Pass                           | The Conductor responsible for the source Task            |

A Pass creates no additional manifest recipient. The submitter can look
up routine acceptances. Notify it of holds, rejections, hold resolutions
and corrections. Group changes that arrive together.

The Conductor can inspect progress without waking for each decision,
including when it follows up on holds. Extend the [Conductor wake rules](deprecated/0195-a-waiting-conductor-wakes-only-for-its-tasks.md)
to wake it and notify the submitter when a required acceptance needs a
plan change. Report the cause, such as a rejection or an ended recipient
that cannot resume. Let unrelated items proceed.

Elapsed time alone never accepts or rejects a delivery. Apply the existing
Budget, deadline, cancellation and deadlock rules to work waiting for a
required acceptance.

When access returns, a Node recovers or a missing record becomes available,
recheck only the affected lookups. Notify the recipient when verification
becomes possible. The recipient can also request a fresh check. Successful
verification leaves the decision to the recipient.

Keep the history available under current access rules even when a Run has
ended. A notification never restarts an ended Run. Only a Run authorized to
resume as the same recipient can take over its outstanding holds. Otherwise
keep them visible and ask the Conductor for a plan change if needed.
[Recovery before delivery](https://github.com/kent8192/aidash/issues/1588)
is a separate decision.

## Graph View and Replay

Show completed items, deliveries, acceptances, holds and rejections in
the queue overview. Opening an item shows each recipient's decision, its
reason and whether the viewer can verify the evidence. Replay shows the
deliveries, decisions and corrections as of the selected time. A later
correction cannot change what an earlier frame shows. Apply the viewer's
current access to both views, including explanations and historical records.

## Earlier deliveries

For results delivered before this change, offer Ask Evidence only when
existing records unambiguously link the recipient and delivered result
to the particular Ask and its accepted reply. Otherwise report that the
answer cannot be verified. Preserve any recorded decisions. Never infer
acceptance from completion or delivery. Checking an earlier delivery cannot
rerun OCR, judge the item again, repeat the Fold or send another result.

## Acceptance for #1606

Run the following checks through the normal entry points. For live OCR,
report matched deliveries, Delivery Holds, accepted deliveries and
independently verified pages separately.

| Scenario              | Required observation                                                                                                                                                                                                                                                                        |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Live OCR              | Process two distinct page images. Ask the same Reviewer twice on each page. Refuse a reply to the closed address, then accept a reply to the current Ask. The Collector can verify the correct reply for each page even when a submission disputes it.                                      |
| Routing               | Distinguish an explicit return, a Host Return answering an Ask and a Host Return along a Pass. Exercise an infrastructure retry, a revised draft and a Back Pass. Preserve the reply across the retry. A quoted ID, an earlier draft or a sibling item cannot supply evidence for new work. |
| Hold and resolution   | Hold both pages and check that the submitter sees two holds and zero acceptances. Accept one held delivery and observe one acceptance and one remaining hold. Preserve the original results, decisions and manifest.                                                                        |
| Retry and conflict    | Lose the response to that hold resolution and retry. Attempt a conflicting stale correction. Confirm one decision change and one notification, with no duplicate count, delivery, Fold or judgment.                                                                                         |
| Access                | Verify a permitted reply across Nodes. Check a private Thread, revocation and an unavailable remote Node. Distinguish confirmed absence from inability to verify. Restore access and recheck without automatic acceptance. No new access or private text crosses the boundary.              |
| Recovery              | Restart the server. Resume as the same authorized recipient and refuse a different recipient. Check one unambiguous historical delivery and one with missing records.                                                                                                                       |
| Multiple recipients   | Exercise the translator and archivist example. Check both counting units, a Goal naming only one recipient and a Goal requiring evidence beyond acceptance. Confirm that results grouped in one notice have distinct references.                                                            |
| Notifications         | Check each submission route. A blocked requirement that needs a plan change wakes the Conductor. Ordinary decisions leave it asleep. Unrelated items continue.                                                                                                                              |
| Graph View and Replay | Inspect a hold, its resolution and a correction. Replay the earlier decisions and repeat after revocation to check current access.                                                                                                                                                          |
| Compatibility         | Complete a queue that never records Recipient Decisions. Check that item completion, slot release, manifest routing and existing team operations still work.                                                                                                                                |
