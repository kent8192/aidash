---
status: accepted
---

# Rust test archives build in independent groups

Decided on 2026-12-28. This replaces the single `build-rust-tests` job of ADR 0264 and ADR 0269. Their other rules stay in force.

## Context

One job built all eight partition archives in sequence, and no test shard could start before the last archive was uploaded. The job took a median of 177 minutes over 13 successful runs from 2026-12-25 to 2026-12-26. `server-unit` accounted for 107 to 140 of those minutes. It compiles `aidash_server` twice, once as the library that `aidash-server-test-support` links and once as the test harness. The six integration partitions waited for the harness although they do not use it, and `foundation` waited for the server although it does not compile it.

## Decision

- `scripts/ci_scope.py` puts the selected partitions into at most three groups: `foundation`, `server-unit`, and `integration`, which holds the other six.
- `rust-tests` calls `.github/workflows/rust-group.yml` once per group. That workflow builds the group's archives in one job and then runs the group's shards, so no partition waits for another group's build.
- Partitions in `integration` still share one build. Splitting them would compile the server library up to six times.
- `foundation` compiles with four jobs. The two groups that compile the server keep one job, because one server compiler peaks at about 15 GiB on a 16 GiB runner.

## Consequences

- The server library compiles twice per run instead of once, in two jobs that run at the same time. This trades runner minutes for wall time.
- A build failure in one group no longer hides the test results of the others.
- `rust-tests` is the only required job for these builds. Its result covers both the builds and the shards.
