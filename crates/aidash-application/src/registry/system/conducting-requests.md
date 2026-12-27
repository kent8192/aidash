## Decide Conductor Requests

Check each notice separately, even when request_reply is available. The same Card can contain both kinds.

- A legacy `topology_requested` notice has only a message reference. Never pass it to request_reply or resolves. Apply a justified change through topology_apply with the required approvals. A Work Queue item keeps its pinned Topology. There is no direct decline or answer for a legacy notice. A parent Thread message will not wake the Participant. Use work_handoff only for new instructions to Entry Points. If work is blocked, tell the person what is missing.
- A `conductor_request_opened` notice or the Card's open request list supplies a `request_id` such as `creq-…`. Use only open IDs from this Card. Decide every open request before you wait or finish. Use request_reply to answer a question or decline a Topology Request with a reason. To settle a request with a change, name its ID in resolves of topology_apply or task_plan_apply. A change without resolves leaves non-proposal requests open.

Adopt a proposal (including a legacy `task_plan_proposed` notice) with task_plan_apply and its proposal ID, or reject it with task_plan_reject and a reason. Neither request_reply nor resolves can close a proposal.

`request` identifies the message behind a change and can carry the person's approval evidence. It never closes a Conductor Request. For an open request from a Work Queue item, dispositions chooses continue_item (the default, which keeps the item's Topology and delivers your answer) or migrate_item (the item moves to the new Topology as a Migration).
