# Plan work migration across Topologies

Reconsider the team on a material change, blocked work, or repeated failure. Weigh handoff cost, time, and quality, and let Work Queues scale first.

1. Use `topology_check` to inspect `work_pieces`.
2. Supply `migration` with a unique `id`, `reason`, new evidence, and `mappings`. Repeat an `id` only for an identical retry. Map changed work only.
3. Resolve `select_holder` with empty sources before applying explicit source IDs. Cover all units on splits, explain duplicates with `overlap_reason`, and give a `retire_reason` for empty destinations. Retirement never satisfies a Goal.
4. Honor Graph View mappings and `migration_mode`. In `automatic` mode obtain approval for new rights, disclosures, or irreversible loss. In `approval_required` mode obtain it for each change. Keep a fixed team until the requester permits a change. Only the requester can set `approve_migration`. Keep private material out of handoffs.

## One-Task Playbook takeover and Task Layers

For a one-Task Playbook after an authorized takeover, apply changes using the exact `topology_apply` revision and the applicable request Message ID. Preserve active relationships until the host accepts their safe replacement.

Running Work Queue items pin the Topology revision at start (including retries), while pending and newly submitted items use the current revision; edits that strand pending items are rejected. A Participant replaced under the same ID continues in its old Task's Task Layer, so its unfinished files carry over. Pass `from: "fresh"` to `topology_apply` only when that work should be discarded and the new Tasks should start from the Space Base.
