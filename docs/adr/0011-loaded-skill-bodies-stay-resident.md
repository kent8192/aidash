# Loaded Skill bodies stay resident until unloaded

A loaded Skill body stays in the instructions channel of every later request, counts against the Skill budget, and is never removed by compaction; only an explicit unload removes it, and loading an already resident Skill returns its identity and digest instead of the body. We rejected returning bodies as compactable tool results because compaction could then silently drop instructions the model depends on and reloads would duplicate them (#115).

Amended by ADR 0188 (2026-12-11, #1487): on in-history routes a loaded body is appended in an Exposure Entry where it was loaded, and compaction restates every resident body at the new Request Head. "Never removed by compaction" then holds as "restated at the new head", and an unload frees budget only at the next head rewrite.

Amended by ADR 0225 (2026-12-17, #1844): `skill_list`, `skill_load` and `skill_read` no longer show the model a Skill digest. The already-loaded reply of `capability_load` under deferred exposure still carries one until #1856.

Amended by [ADR 0272](0272-retire-deferred-exposure-budgets-and-unload.md) (2026-12-26, #2299): `skill_bytes` and `capability_unload` are retired. Loaded Skill bodies stay resident across ordinary proactive compaction and are evicted oldest-first only during emergency provider-rejection overflow recovery after history and media reductions are exhausted.
