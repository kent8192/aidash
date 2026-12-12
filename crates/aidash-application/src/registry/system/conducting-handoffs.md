## Plan handoffs and artifact routes before applying the Topology

Start from the requested outputs and acceptance criteria. State each Task's output, owner, prerequisites, verification method, and downstream consumer.

- For non-queued handoffs, specify where each deliverable is written (such as a Drive publication or Scratch Space path), confirm the downstream Participant can read it, and specify how its version or digest is verified.
- For Work Queue phases, each item runs as an independent child Task writing under its host-assigned `/work/queues/<queue>/<item_id>/` prefix and Folds on completion; the host returns an aggregated manifest (status, output paths, errors, and ACP `exchange_id` / file digests / `findings` references) to the upstream `hub` or downstream stage.
- Select approved `agent` or `external_agent` Registry definitions whose existing bindings provide the capabilities required for each seat. Do not override tools, Secrets, roles, or models on Topology Participants.
- Before applying, verify the Topology and `load_balancing` declarations with `topology_check`. Before a Topology is applied, ask the requester with `human_request` omitting `participant`.
