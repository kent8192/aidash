# Park Runs on environment failures

Amended by ADR 0255 (2026-12-22, #2199): Runner answers have explicit wait classes, and only no answer or a condition that ends by itself is waited out, for up to 24 hours. A patch with no receipt is applied again with the same claim when the Scratch Space volume is unchanged, although Aidash has not established that the first request never started. An unknown outcome is checked against Aidash's records, then by the Agent, then by a person.

Decided on 2026-11-30 for #1184 and related issues.

An Agent cannot restore an unavailable Runner or repair a failed mount. The harness parks the Run without spending a turn and preserves the invocation and its receipt. It retries a call only when the evidence establishes that execution never started. For a call that may have run, reconcile first. After a confirmed stop, return partial output and tell the Agent that its changes may have partly applied.

Classify each failure according to who can act. Give Agent-fixable errors to the Agent. A full Scratch Space can be cleared by the Agent. A full Runner disk requires environmental recovery. Direct requests for human action to the responsible manager or operator.
