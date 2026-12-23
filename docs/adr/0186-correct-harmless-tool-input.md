# Correct harmless tool inputs when intent is clear

Amended by ADR 0258 (2026-12-22, #2199): the repeat guard counts every `rejected` result by its code, not only Agent-fixable errors. The second result states that a third identical refusal pauses the Run. Failures of outside services do not count. Result text states facts and available means and gives no orders.

Decided on 2026-11-30 for #1184 and related issues.

Treat null in optional fields and nil in optional UUIDs as omitted. Treat an empty string as omitted only where empty is invalid. Clamp a read at EOF, snap a mid-character offset back to a UTF-8 boundary and lower an excessive search budget to its maximum. Report the correction in the result.

Refuse risky changes to write or delete targets, authority or money. For Agent-fixable refusals explain the problem, allowed inputs and a corrected example. Warn after two consecutive identical calls with the same Agent-fixable error. Pause and ask the requester on the third. Clear the count when the Run resumes. Environmental waits do not count.
