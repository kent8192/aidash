---
status: accepted
---

# Rust test archives build in independent groups

Decided on 2026-12-28. This replaces the single `build-rust-tests` job of ADR 0264 and ADR 0269. Their other rules stay in force.

Amended on 2026-12-30: ADR 0283 retired the suites of `identity`, `persistence`, `collaboration`, `federation` and `knowledge-marketplace`. `integration` now holds only `execution`, and every partition runs in two shards. The counts below are those of the decision date.

## Context

One job built all eight partition archives in sequence, and no test shard could start before the last archive was uploaded. The job took a median of 177 minutes over 13 successful runs from 2026-12-25 to 2026-12-26. `server-unit` accounted for 107 to 140 of those minutes. It compiles `aidash_server` twice, once as the library that `aidash-server-test-support` links and once as the test harness. The six integration partitions waited for the harness although they do not use it, and `foundation` waited for the server although it does not compile it.

## Decision

- `scripts/ci_scope.py` puts the selected partitions into at most three groups: `foundation`, `server-unit`, and `integration`, which holds the other six.
- `rust-tests` calls `.github/workflows/rust-group.yml` once per group. That workflow builds the group's archives in one job and then runs the group's shards, so no partition waits for another group's build.
- Partitions in `integration` still share one build. Splitting them would compile the server library up to six times.
- `CARGO_BUILD_JOBS` is 4 in every step that compiles at most one server crate at a time, and 1 in the others. One server compiler peaks at about 15 GiB on a 16 GiB runner, so two must not overlap. One job also hands rustc one job token, which limits it to one code generation thread. `scripts/test-rust.sh --build-library` compiles the server library alone before the integration binaries, so that step can use four jobs, and so can `server-unit`, whose harness is its only server compiler.
- `server-unit` does not compile the server library. Only `aidash-server-test-support` linked it there, and no library test uses that crate, but Cargo builds every dev-dependency of a package. `server/Cargo.toml` therefore makes it a dev-dependency under `cfg(not(aidash_library_tests))`, and `scripts/test-rust.sh` sets that cfg for the `server-unit` archive. In run 52313169912 the library took 64 of that job's 152 minutes. A library test that starts to use the crate fails to compile in this job.
- `collaboration` runs in six shards and every other partition in two. Its scenarios mostly wait for workers. In run 52313169912, which runs every test binary to the end, its first shard took 97 minutes, and no shard of another partition took more than 33.
- Every server build in CI compiles through `scripts/ci-rustc/rustc`, which gives the compiler four front-end threads for this repository's own crates. Type checking, borrow checking and collecting the functions to generate take most of the time and otherwise use one core. On hosted runners, the same commit took 63 minutes to compile the server library with one front-end thread and 28 with four, both with 4 Cargo jobs (run 52367852348). The number of Cargo jobs alone made no difference: 58 to 63 minutes with 1, 2 and 4. `-Zthreads` is not a stable option. Builds that ship therefore do not use it, and a compiler that crashes runs again with one thread.
- The shared release binaries of a pull request build without LTO, with 64 codegen units, two Cargo jobs and `aidash-server` itself at `opt-level = 1`. Of four combinations in run 52348782525, that one was the fastest: 77 minutes for the server crate. One job took 98 minutes, and four jobs lost the runner or swapped for more than 140.
- `scripts/measure-server-rustc.py`, which runs every server build in CI, limits that build to the runner's memory minus 1.5 GiB. The server compiler fills whatever the runner has and had left as little as 0.25 GiB for everything else. On 2026-12-27 and 2026-12-28, 10 of 88 finished server build jobs ended because the runner lost contact with GitHub. That the missing memory caused this is likely but not proven. Above the limit the kernel swaps out the build itself, so the runner agent keeps its memory.
- Build jobs ask for 32 GiB of swap instead of 16. One server compiler needs over 33 GiB of memory and swap together. In run 52363467254 it used all 14.8 GiB it could hold and all 19 GiB of swap, and was killed. Test shards keep 16 GiB, because their databases need the disk.
- The same script sets 64 code generation units for debug builds, where the default is 16. LLVM holds several units in memory at once, at the end of the build when the compiler already uses the most. The `server-unit` harness, which also carries every library test, took 66 minutes with 16 units, 43 with 64 and 52 with 256 on the same commit (run 52396828008). In run 52376947893 it had lost its runner after 86 minutes with 16.
- `isolated-runner` runs in two shards, each with its own cluster. Its tests take turns on one cluster, so more threads cannot shorten them. In run 52376947893 they took 107 of the job's 168 minutes, which made it the longest path of the whole run. Two shards compile the server twice. That costs one more runner for about an hour.

## Consequences

- `server-unit` and `integration` each compile the server once, at the same time: the test harness in one and the library in the other. No job compiles it twice.
- A build failure in one group no longer hides the test results of the others.
- `rust-tests` is the only required job for these builds. Its result covers both the builds and the shards.
