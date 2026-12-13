# Every event is recorded first, and a Duty Trigger is a subscription to recorded events

Decided on 2026-12-13 in the grilling on systems a Tenant builds for itself (umbrella Issue #1654; #1656 decisions 1 to 17). Some Duties may skip an input while they are busy. Others must account for every input they accepted: an invoice expected by the end of the month, a CI result expected within 30 minutes. Today an event goes through booking, the halted check, the Router, the overlap skip, the Budget and the start, in that order. A Duty with a Router sees every event, and a Duty without one skips an event that arrives while its previous Task is open. `duty_pending_events` holds only a Watcher's output and Duty completion events until they are delivered. Nothing records how far each receiver has come, and nothing can say "deliver this event at that time".

## Decisions

- **One intake records every event before anything processes it.** The events of one Duty are then processed one at a time, in recorded order. `duty_pending_events` is absorbed into the intake. An event that cannot be recorded, at the Tenant storage limit or during a database failure, is not accepted, and its sender gets a refusal.
- **An event has one shape whatever its source.** It carries its source, topic, key, payload, time and cause. A Duty Trigger becomes a filtered subscription to recorded events, so a new source needs no new kind of Trigger. The new sources are committed data changes and events that Agents, Script tools and Tenant Apps send.
- **Only something that already acts for a person reacts to an event.** That is a Duty, as its Requester; a Task waiting on a trigger; and an open Tenant App screen, which only refreshes what it shows. An event never carries authority (ADR 0142): when one person's edit wakes another person's Duty, the Duty acts as its own Requester.
- **Each Trigger chooses what happens to events that arrive while its Duty is busy.** `skip` is the default and today's behaviour. `all` processes every event in order. `latest per key` lets a newer event with the same key supersede one that has not started; the superseded event stays in the record and names the event that superseded it, and an event without a key cannot use this choice. No limit applies to how many events wait. The Duty's page shows how many wait and how long the oldest has waited.
- **A data-change event points at the change and carries no values.** It names the Collection, the Record, the new version, the kind of change, the changed fields, who and when. The receiver reads the Record with its own authority, so subscribing gives no access to values. A Trigger may carry one search condition, which Aidash evaluates at delivery as the Duty's Requester. An event that does not match is recorded as filtered and starts nothing.
- **A sent event belongs to one Node.** The sender names the Node and needs `node.use` on it. Subscribing needs `node.read` on that Node, checked when the subscription is made and again at every delivery. A sent event carries a payload, within the existing event size limit.
- **A Duty does not receive the events its own Tasks cause, and a chain of causes stops at depth 8.** A Trigger can opt in to its own events. The event past depth 8 is recorded as skipped with the reason "chain too deep". Depth 8 is a fixed number because it protects against a loop, not against cost.
- **A Delayed Event is an event with a delivery time.** It waits in the intake and is delivered once, with the 15-second granularity of time triggers. It joins the Duty's order at its delivery time. Sending again with the same topic and key replaces the one that waits, and it can be cancelled by topic and key. Aidash does not decide that something is missing: the receiver checks the data when the event arrives. A result that comes after the deadline is recorded under the same key and stays traceable.
- **Aidash retries only until a Task starts.** A failure before that, such as a database outage or a stopped worker, leaves the event pending, and it is retried at growing intervals with no attempt limit. A failure after a Task has started is not retried, because an external effect may already have happened (ADR 0106); the Duty's page shows the event as failed. The Duty's Requester, or a person who may administer the Duty, can redeliver one recorded event to that one Duty. The event keeps its id, so a redelivery is the same logical action, and other receivers are unaffected.

## Considered Options

- **Leave today's delivery alone and add durable delivery as a second path beside it.** Rejected: its one merit was that existing Duties keep their behaviour, and the single intake gives that by making `skip` the default.
- **A subscription that a Tenant App or a Script tool holds for itself.** Rejected: a subscriber that acts for nobody would need an authority of its own, which ADR 0142 refused for Duties. A Duty reacts, and the Script tool runs inside it.
- **Carry the values before and after in a data-change event.** Rejected: subscribing alone would hand over the values. The receiver reads them with its own authority instead.
- **A Watcher that patrols for what is overdue.** Rejected as the only means: every patrol starts a Pod, whether or not anything is overdue. It stays possible.
- **An "expectation" in the core: register a key and a deadline, and Aidash emits an event when nothing arrives.** Rejected: delivery at a time is the smaller, general part. Whether something is missing stays the Tenant's judgement, made on the data at that moment, so a condition over several events is Tenant data and code and the core holds no rule engine.
- **No rule against loops, and the Budget stops them.** Rejected: an ordinary Duty that recomputes a status and writes it back would wake itself with every write.
- **A cap of 1,000 waiting events, with later ones recorded as "full" and dropped.** Rejected: this work adds no new fixed limit (ADR 0146; #1654 decision 10), and a dropped event is exactly what `all` promises not to have.
- **Merge waiting events for the same subject into the newest one automatically.** Rejected: it conflicts with accounting for every accepted input. It became the Trigger's explicit third choice, and the superseded event stays in the record.

## Consequences

- This amends ADR 0142: its triggers, its Router and "an event is input, never a requester" stand, and the skip on overlap becomes one of three choices on the Trigger.
- **Breaking:** the intake replaces `duty_pending_events`. Existing Duty configurations keep `skip`.
- No cap bounds waiting events. When an event cannot be recorded, for example at the Tenant storage limit, the new event is refused; nothing already accepted is dropped.
- A Router costs a Pod start for each event, so a subscription to a busy Collection needs the Trigger's search condition.
- The Duty page gains an Events section: pending, delivered, failed, skipped, filtered and superseded events, with redelivery.
- Data-change events and the Trigger's search condition arrive with Collections (#1655), events sent from scripts with the Script SDK (#1657), and the Tenant App screen as a receiver with Tenant Apps (#1658).
- Three points are not decided here and are listed as open in #1656:
  - how long a processed event stays in the record;
  - what `all` and `latest per key` mean for a Duty with a Router. Today its Router sees every event together with the Duty's open Tasks, and "busy" was defined only for a Duty without one;
  - whether `duty_notify` (ADR 0142, amendment of 2026-11-19), which addresses one `node_event` trigger on another Node, stays beside events sent to a topic of a Node.
