# Rolling out remote Outside Versions

Upgrade every Task Home before enabling upgraded execution workers for
`deliverable_note`. A v3 advertisement alone does not establish that a Home
persists Outside Version bindings.

1. Drain remote workers and finish in-flight settlements. In a deployment
   where Nodes serve both roles, keep remote execution stopped throughout
   the upgrade.
2. Upgrade all Home servers. Verify with a canary that the Completion's
   pinned version resolves through the handed-over ID in Home lineage.
3. Upgrade all workers sharing each receiver database together. Receiver
   notes now include a producing attempt in the local JSON ledger. Older
   workers cannot read those entries. Keep old workers out of that database.
4. Resume execution. Check that the same ID appears in the receiver and
   Home settlements and only new outputs appear after continuation.

A newer receiver sending to an older v3 Home is unsupported. That Home can
commit a handed-over ID without its binding. Stop the rollout if this occurs.
Preserve the frozen record and the original Completion for reconciliation.
Retry an unknown outcome with the exact frozen version and bytes. An upgrade
and retry alone cannot restore a binding omitted by a previously committed
Home settlement. Never regenerate the manifest or change a producer on retry.
