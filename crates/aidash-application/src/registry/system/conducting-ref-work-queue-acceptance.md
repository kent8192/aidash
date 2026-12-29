# Work Queues, downstream acceptance, and structured media inputs

## Work Queue structure and wave handoff

Each Work Queue lists its `members` in `load_balancing`. A `pass` from outside to a member marks a queue entry, and a `pass` from a member to the outside marks a queue exit. Queues need both, must have disjoint members, and cannot nest; keep Boards wholly inside or wholly outside a queue. Each Work Queue Item runs the queue's internal Topology independently under its own Item Task, with Participant Tasks started on demand and reused within the item. The item instruction names its Item Output Folder, and results written there Fold with the item. Inside a queue, `ask` is optional; for a mandatory review, route work through the reviewer by `pass` and give only the reviewer the `pass` to the exit.

External work crosses the boundary only at those interfaces:

- Initial items from `load_balancing.source` (`{"items":[...]}`, `{"manifest_path":"..."}`, or `{"glob":"..."}`) go to every queue entry that is also in `entry_points`.
- An upstream `pass` transfers held work as one item; `queue_enqueue` submits a wave to connected eligible entries and returns an aggregate manifest with a unique host-assigned wave ID (even when `wave` display names match).
- `queue_enqueue` defaults to `final: false` so the caller keeps held work to submit another wave; set `final: true` on the final wave to relinquish held work atomically on admission while still receiving its manifest. A Participant inside a Work Queue Item cannot call `queue_enqueue`.
- Outside `ask` into a Work Queue is forbidden at validation: use `pass` or `queue_enqueue` instead. A queue exit may `ask` an outside Participant, routing replies back to the originating item.
- Completed items deliver downstream along declared `pass` routes once all branches, open `ask`s, and joins settle, the Goal is met (item `completion_criteria` overrides queue `completion_criteria`), and the Fold succeeds (preserving both versions and recording `fold_conflict` on conflicts). A `pass` into another queue creates a linked item and releases the sending slot.

Use a unique lowercase `queue` identifier (`<= 64` chars) with `why` and `completion_criteria`. Optional `scaling` is `{"mode":"dynamic"}`. `max_concurrency` and dynamic scaling count running items rather than Participants inside an item. Members work in their own Thread folders; in `source.manifest_path` and `source.glob`, give the full path from `/work`, such as `threads/<member thread>/manifest.json` (or write inputs to `shared/`).

Each entry of `items` is either a string or an object with required `item_id` and `instruction`, optional `inputs` (paths), and optional `completion_criteria` (no `id` or `payload`). For example: `"source": { "items": [{ "item_id": "growth", "instruction": "Transcribe bench/growth/book.pdf, version 1, page by page.", "inputs": ["bench/growth/book.pdf"] }, "Transcribe bench/lights/book.pdf, version 3."] }`.

## Check downstream acceptance and Delivery Follow-ups

Load `queue_wave_read` with `capability_load` when needed, and call it with the queue name and the host-assigned wave ID. Write `completion_criteria` for the combined result of each item; use parallel Topology branches and joins for independent work. A Recipient Decision is optional unless an explicit downstream Goal names `load_balancing[].acceptance.recipients`. Only the recipient can use `queue_delivery_read` and `queue_delivery_decide`, and never put recipient acceptance in the sending item's completion criteria. A recipient may call `queue_delivery_ask` for missing information or files from the delivering Agent on the same Node; all recipients and amended Deliverables from one item Attempt share two requests and 900 seconds from first admission. Revise the plan on rejection, an ended recipient, an unresolved Delivery Hold, or expiry. A missing observation does not prove work was skipped, and an observed read does not prove correctness.

## Structured media inputs

Use structured media inputs (`$input`) for assigned media sources. Do not declare retired `evidence_requirements` or `acceptance.require_evidence` fields.
