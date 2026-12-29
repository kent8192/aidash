# Inspect a Run's context after recovery

1. Identify the Run, execution generation, Task, Workspace, and pinned
   Agent version. Confirm the recovered Run has the same identity.
   A replacement starts a new Run.
2. Check the Goal revision and current access. Verify that another
   Agent joining the Task neither changes the Goal nor expands access.
3. Compare the Board with the Task's Messages. A Board entry uses the
   same Message ID, replies, attachments, and unread state. Check current
   Work Claims and published Artifact versions alongside the Messages.
4. Check the next turn after a tool result. A mention or question should
   appear separately from the result. Confirm stops, loss of membership,
   and spending limits take effect even when the Run reads no Notice.
5. Inspect automatic context on startup and recovery. Exclude Workspace
   Memory titles, bodies, and summaries. An explicit `memory_lookup`
   rechecks access and source availability. See [Memory recovery](home-ledger-recovery.md).
6. Recheck each pinned Skill and tool against current access. A changed
   schema or a revoked Connection cannot acquire authority through
   recovery. Use the [capability checks](registry-capabilities.md) to
   distinguish discovery, loading, and invocation.

Use only authorized, sanitized records for diagnostics. Keep credentials,
private Scratch, and unrelated Workspace data out of shared reports.
