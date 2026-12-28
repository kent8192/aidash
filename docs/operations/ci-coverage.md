# CI coverage uploader

Earlier distribution-specific job details are retained in the
[historical CI register](../history/ci-coverage-before-gke.md). Current manual
cluster acceptance supports Kubernetes with kind; historical job names and
results do not validate the GKE migration.

Application PRs run **CI** (`ci.yml`). Pushes to `develop/**`, including merges
into `develop/0.1.0`, run **Release CI** (`release-ci.yml`), which calls the same
CI suite at that exact source commit. Main retains CI's authenticated release
verification. The PR check remains **CI Success**; release automation accepts
only the exact successful develop push from Release CI as source evidence.

The Rust coverage upload job installs Codecov CLI 11.3.1 from PyPI through the pinned
`codecov/codecov-action`'s official `use_pypi` input. OIDC authentication,
the explicit LCOV input and `fail_ci_if_error: true` remain required.

## Shared acceptance binaries

PRs build `aidash` and `manage` with `--release` and Cargo's local ThinLTO
(`lto = false`). This avoids running cross-crate optimization separately for
both executables. The browser, collaboration, federation and Bruno jobs use
the same verified pair. An expired artifact takes the same build path.
Release CI on develop retains the shipping profile, including cross-crate
ThinLTO. It remains the check for regressions specific to that optimization.

## E2E-only coverage floor

Codecov reports all partitions together. The **Rust coverage upload** job also
runs `scripts/e2e-coverage-gate.py` on the same LCOV files, and the job fails
when coverage from E2E tests alone drops below the floor in
`scripts/e2e-coverage.toml` (Issue #1127).

- **What counts as covered:** only hits from the integration partitions
  (identity, execution, persistence, collaboration, federation,
  knowledge/marketplace). These run the server against disposable PostgreSQL and
  fake services. Hits from the foundation and server-unit partitions do not count.
- **What is measured:** every instrumented line any partition loaded, so code
  that no E2E test links still counts as uncovered.
- **What is left out:** `tests/` directories, `tests.rs` and `*_tests.rs` files,
  migrations, items gated on `cfg(test)`, and the globs listed under `[[exclude]]`
  with their reasons.

Raise `threshold` in the same PR that adds E2E coverage, and never lower it to
land a change. The program's goal is `target` (90%). To see the per-component
table locally, download the `rust-coverage-*` artifacts of a full CI run into one
directory and run `python3 scripts/e2e-coverage-gate.py <directory>`.

## Partitioned execution

Sixteen independent test jobs execute the locked Cargo targets across eight
partitions: `foundation`, `server-unit` (library tests only; zero-test server
binaries are not compiled as test harnesses), `identity`, `execution`,
`persistence`, `collaboration`, `federation`, and `knowledge-marketplace` (see
[ADR 0269](../adr/0269-rust-tests-use-template-databases-shared-containers-and-partition-binaries.md)).
Integration tests are consolidated into six partition binaries under
`server/tests/` plus four process-isolated binaries (`execution_pods`,
`page_reading`, `provider_credentials`, `authority_changes`) that mutate
process-global state. `scripts/rust-test-partitions.py` inventories the actual
Cargo targets; unmapped targets fail the inventory instead of silently losing
coverage.
Each partition has two shards, except `collaboration`, which has six
(`SHARD_COUNTS` in `scripts/rust-test-partitions.py`). Cargo's target runner lists
each test binary, sorts its exact test names and deals them out to the shards in turn.
This splits large unit-test and consolidated integration binaries without
running each test in a separate process. Parameterized cases retain their full
identities, and default concurrency is `RUST_TEST_THREADS=4`.
`scripts/test-rust.sh --coverage --partition NAME --shard 1` prepares the
extension-enabled PostgreSQL image, starts one shared PostgreSQL and NATS
container pair via `aidash-test-env` for non-`foundation` partitions, injects
their URLs so every test binary clones an on-demand migrated template database
(`STRATEGY FILE_COPY`), and writes `coverage/rust-NAME-1.lcov`; shard 2 writes
`-2.lcov`, and so on. Omitting `--shard` runs the complete partition.
In CI, `build-test-postgres` builds the disposable image once alongside the
Rust archive producer (using GHA layer caching via `docker/build-push-action`)
whenever any partition other than foundation is selected. The database shards
download and load the same verified archive into separate local Docker daemons.
Each shard still creates its own containers and databases. A missing artifact
after expiry triggers a local build at the verified checkout. A partial,
corrupt or mismatched download fails the shard before the tests run.
Each build and test job first runs `scripts/free-ci-runner-disk.sh`, which
removes preinstalled toolchains no Rust test uses, and activates runner swap
with `scripts/setup-ci-swap.sh` (re-verifying active swap and the root disk
reserve after cache restore and archive downloads).

The uploader waits for all shards and checks the exact set of nonempty LCOV
artifacts. It submits all reports together with `flags: rust`; Codecov combines
execution counts for shared source files. An absent or failed shard prevents
the upload. `CI Success` also requires every partition and the upload separately.

In CI, `rust-tests` runs up to three groups in parallel: `foundation`,
`server-unit`, and `integration` for the other six partitions (see
[ADR 0280](../adr/0280-rust-test-archives-build-in-independent-groups.md)). Each
group has its own build job, and its test shards start as soon as that job ends.
The two groups that compile `aidash_server` use `mold` linking and runner swap, and
one Cargo job wherever two server compilers could overlap (ADR 0280, ADR 0264). A build job streams each
selected partition with `--build-archive --clean-test-binaries`,
bundling `aidash-test-env` and required `CARGO_BIN_EXE_*` application binaries
alongside `BUILD_SHA` and `rust-tests-<partition>.sha256`. Full 8-partition runs
(shared-core PRs and `Release CI`) enable `--coverage` (`cargo llvm-cov show-env`),
bundle `cargo-llvm-cov`, and enforce the E2E-only coverage floor plus Codecov
upload. App-local PRs running a subset of partitions build plain uninstrumented
test archives and skip the coverage upload because the E2E floor requires all
six E2E partitions together. All shards download that partition's archive from
the same run; `scripts/restore-rust-partition.sh` verifies `BUILD_SHA` and
streams exact SHA-256 checks (`hashlib.file_digest`) before restoring the
archive and optional `cargo-llvm-cov` binary. Each shard runs
`--run-archive --shard N` at the same absolute workspace path with an empty
target and, when coverage is enabled, generates its own workspace report with
`cargo llvm-cov report`.
Build archives expire after five days. If the archive has expired (leaving an
empty download directory) and `git rev-parse HEAD` matches the expected workflow
SHA, `scripts/restore-rust-partition.sh` installs prerequisites and sets
`AIDASH_ALLOW_ARCHIVE_REBUILD=1` so the shard runs the locked single-step
command for its original partition and shard. Partial downloads, checksum
mismatches, or `BUILD_SHA` mismatches always fail closed.

Local single-step coverage commands select `--workspace` and restrict execution with
`--exclude-from-test`, while ordinary test commands retain their package selection.
This instruments shared application and harness code called by server integration
tests without repeating their unit suites. With package-only coverage, the
successful reports at `b0a14cad` contained application code only in foundation:
peer admissions and desktop protocol use cases incorrectly had zero hits even
though server tests exercised them. The all-thread reports retain those hits
when merged. Existing thresholds, exclusions and required partitions are unchanged.
An instrumented two-crate regression checks that server tests contribute coverage
to a dependency while its unit tests remain excluded from that partition.

Bruno runs every endpoint and scenario in the contract manifest rendered from `contracts.json` in its own required job; only
sanitized source identity, executable hashes and assertion results are archived.
Both LLVM export and Codecov exclude test directories, `tests.rs`, and sibling
`*_tests.rs` modules so those test bodies do not contribute to application coverage.

## Manual cluster acceptance and historical CI results

Cluster recovery, transaction cluster recovery, and isolated capability runtime
acceptance run manually outside CI. Their scripts and evidence checks remain
available, but they are not prerequisites of `CI Success`.

The isolated capability gate prepares the same extension-enabled PostgreSQL
fixture before running its library and integration targets. Its Cargo cache is
outside the instrumented coverage shards.

Before creating the isolated cluster, the gate compiles these exact Cargo targets
and lists their tests. Every acceptance identifier must resolve to a listed test
or its parameterized cases. This catches stale module paths and renamed migration
tests before provisioning. The final reducer still requires successful execution,
the unchanged source fingerprint, isolation admission, and crash recovery;
inventory validation alone cannot pass the gate.

The former isolated capability CI job had a sixty-minute limit. Its cold run at
[`3d05da43`](https://github.com/kent8192/aidash/actions/runs/37337525795/job/111855956903)
spent eleven minutes building, twenty-one minutes passing all 96 capability
tests, and three minutes passing all 24 migration tests before reaching scoped
remote authorization. The former forty-minute limit cancelled that final suite.
That budget retained every target, isolation assertion, and artifact check.

The Kubernetes gate imports its backend, frontend and PostgreSQL images into
its owned kind cluster before acceptance starts. Import failures fail the gate;
the cluster guard owns cleanup. The retired profile's image transport analysis
is preserved in [the historical coverage guide](../history/ci-coverage-before-gke.md).

Transaction fault cases wait for the prior server generation to terminate after
a rollout and forward HTTP to the single current ready Pod. A successful rollout
can leave old Pods draining; their recovery loops must stop before submitting a
new transaction with a different fault selector. This preserves the required
before/after durable cuts instead of allowing an older controller to complete
the new transaction outside the selected cut.

Cluster diagnostics run the registered `manage diagnostics` command inside the
same backend image loaded into the test nodes. The static command requires no
runtime credentials and uses no network. This avoids compiling a second host
executable after the Docker build and binds the diagnostic SQL to the tested
runtime image.

Each distribution's transaction gate runs three independent partitions:
Coordinator durable cuts (42 repetitions), Participant durable cuts (30), and
lifecycle cases (33). Their disjoint union retains all 105 repetitions, all
before/after cuts, COMMIT/ABORT branches, and three repetitions per case. Every
partition provisions the same sixteen-Node topology. Transaction profiles skip
browser installation because they exercise the actual HTTP and database/process
boundaries; the separate CI browser gates remain required. Each run records the
expected cases and selected partition alongside actual results.

At [`3621a96c`](https://github.com/kent8192/aidash/actions/runs/37343926155), the
single retired cluster profile and Kubernetes transaction jobs reached the ninety-minute deadline
after 104 and 98 successful repetitions respectively. No recorded assertion
failed; remaining repetitions and cleanup could not complete. Driver regression
tests check the new partition inventory against the complete acceptance contract,
without reducing case counts or recovery bounds.

## Required Clippy checks

The required Clippy matrix checks each Cargo workspace once: the backend with
all features, plus the existing desktop and infrastructure observer threads.
Each job has its own Cargo cache and denies warnings. Trunk retains formatting
and the other linters; it excludes Clippy in hosted CI because its nearest-package
grouping launched repeated `--workspace` commands against the same build directory.
[The run at `3d05da43`](https://github.com/kent8192/aidash/actions/runs/37337525795/job/111855956995)
reported no lint findings, but two commands exceeded their ten-minute limits
while compiling and waiting for Cargo locks. The explicit matrix avoids those
duplicate invocations and remains a prerequisite of `CI Success`.

## Download outage

On 2026-10-05, [CI run 37242692329](https://github.com/kent8192/aidash/actions/runs/37242692329)
at `43109d948672556110f63040989e12aec0eafee0` completed every Rust test and
generated LCOV, then failed while downloading the CLI from `cli.codecov.io`:

```text
curl: (35) OpenSSL/3.0.13: error:0A000410:SSL routines::sslv3 alert handshake failure
gpg: can't open 'codecov.SHA256SUM.sig': No such file or directory
```

The same endpoint failed TLS negotiation from macOS, while PyPI remained
reachable. [Codecov issue #1975](https://github.com/codecov/codecov-action/issues/1975)
reports the same errors. The upstream report was already open when inspected
on 2026-10-05; no additional upstream report was submitted.

The [official PyPI input](https://github.com/codecov/codecov-action#arguments)
avoids this endpoint. It uses pip's package download checks instead of the
standalone binary's GPG signature verification. The CLI version is pinned
instead of selecting the newest package on each run.

Remove `use_pypi: true` after the versioned CLI binary, checksum and signature
downloads succeed and the normal Action path uploads coverage in CI. Keep
`version: v11.3.1`, `use_oidc: true` and `fail_ci_if_error: true` in that normal
configuration. Closing the upstream issue alone does not establish recovery.

## Validation

The pinned Action's wrapper successfully installed CLI 11.3.1 in a temporary
virtual environment with `CC_USE_PYPI=true`, `CC_VERSION=v11.3.1` and
`CC_DOWNLOAD_ONLY=true`. The installed CLI reported version 11.3.1 and accepted
`upload-coverage --help`. Workflow inputs were checked against that Action's
`action.yml`; formatting and local documentation links passed validation.
An authenticated upload still requires a new GitHub Actions run.

## Independent cluster failure

The same run's `Cluster recovery (retired cluster profile, remote-memory)` job failed before its
acceptance tests, while Cargo fetched `web-sys` from crates.io inside the Docker
build:

```text
[55] Failed sending data to the peer (OpenSSL SSL_read: SSL_ERROR_SYSCALL, errno 0)
```

Other cluster jobs built the same backend successfully, and a fresh request to
the `web-sys` index succeeded. Retry this job once the workflow run finishes;
its build failure does not justify changing application behavior or weakening
the acceptance checks.

## Browser dependency mirror

[The Kubernetes remote-memory job at `3d05da43`](https://github.com/kent8192/aidash/actions/runs/37337525795/job/111855957789)
stopped before cluster assertions when Playwright's Ubuntu package installation
reached its ten-minute deadline with exit 124. Its package URLs still used the
Azure HTTP mirror despite the source-list rewrite. The
[runner image configuration](https://github.com/actions/runner-images/blob/main/images/ubuntu/scripts/build/configure-apt-sources.sh)
resolves these URLs through `/etc/apt/apt-mirrors.txt`. The shared
`scripts/configure-ci-apt.sh` helper rewrites the mirror list and direct entries
for browser and desktop lint setup to the Ubuntu HTTPS archive, retaining
priorities, timeout settings, and the installation deadline. No third-party issue
was submitted for this observed transport failure.

The ideal path is the ordinary `playwright install --with-deps chromium` against
working runner sources. Remove the URL rewrite after unmodified hosted sources
complete the same bounded installation reliably across the browser and cluster
jobs; keep the deadline and required acceptance assertions.

## Standalone products

The `standalone-pages` job installs wasm-pack once and builds both release
bundles in the enterprise Cargo workspace. Three required checks run in parallel
after the uploads finish.

- Marketplace lints native and WASM targets and tests its Pages in Chromium.
- Authentication runs the same checks for Auth and downloads both bundles
  because its browser fixture signs in through the Marketplace BFF.
- Native service acceptance builds the two service binaries and runs
  `scripts/test-standalone-services.py` with both bundles and disposable PostgreSQL.
  It starts no Cloud server, worker, NATS or Cloud migrations.

`CI Success` requires the producer and all three consumers on full CI and
when a scoped change selects the standalone products.

`Standalone container acceptance` uses a separate runner to build all four
images and run `scripts/test-standalone-compose.py` against the actual Compose
profiles, frontend proxies and loopback PKCE transport. It is also required by
`CI Success`; its Docker storage is independent of the native Cargo job.

Infrastructure contracts render both independent `enterprise/compose.yaml`
profiles and all standalone Helm examples, checking migration/seal ordering,
runtime-only credential mounts and build paths. GCP and Cloud Helm contracts
cover the managed common-auth profile and private mTLS Secret on server and
worker. They do not deploy a cluster or publish images.

Library tests in the Enterprise thread additionally exercise signed OIDC/BFF
flows, Product Session and refresh boundaries, mTLS peer permissions and source
lifecycle, real service-role isolation and cross-schema FK rejection. These
local/hosted fixtures do not establish live GCIP, cluster deployment, provider
billing or production cutover acceptance.
