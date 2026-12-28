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
- `CARGO_BUILD_JOBS` is 4 in every step that compiles at most one server crate at a time, and 1 in the others. One server compiler peaks at about 15 GiB on a 16 GiB runner, so two must not overlap. One job also hands rustc one job token, which limits it to one code generation thread. `scripts/test-rust.sh --build-library` compiles the server library alone before the integration binaries, so that step can use four jobs, and so can `server-unit`, whose harness is its only server compiler.
- `server-unit` does not compile the server library. Only `aidash-server-test-support` linked it there, and no library test uses that crate, but Cargo builds every dev-dependency of a package. `server/Cargo.toml` therefore makes it a dev-dependency under `cfg(not(aidash_library_tests))`, and `scripts/test-rust.sh` sets that cfg for the `server-unit` archive. In run 52313169912 the library took 64 of that job's 152 minutes. A library test that starts to use the crate fails to compile in this job.
- `collaboration` runs in six shards and every other partition in two. Its scenarios mostly wait for workers. In run 52313169912, which runs every test binary to the end, its first shard took 97 minutes, and no shard of another partition took more than 33.
- The shared release binaries of a pull request follow the same rule, without LTO and with `aidash-server` itself at `opt-level = 1`. In run 52254134951 the previous settings reached the job's 180-minute limit, with the server crate alone compiling for more than 130 minutes.
- `scripts/measure-server-rustc.py`, which runs every server build in CI, limits that build to the runner's memory minus 1.5 GiB. The server compiler peaks at about 14.5 GiB and had left as little as 0.25 GiB for everything else. On 2026-12-27 and 2026-12-28, 10 of 88 finished server build jobs ended because the runner lost contact with GitHub. That the missing memory caused this is likely but not proven. Above the limit the kernel swaps out the build itself, so the runner agent keeps its memory.

## Consequences

- `server-unit` and `integration` each compile the server once, at the same time: the test harness in one and the library in the other. No job compiles it twice.
- A build failure in one group no longer hides the test results of the others.
- `rust-tests` is the only required job for these builds. Its result covers both the builds and the shards.
