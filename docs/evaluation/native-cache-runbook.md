# Verify and roll out Native prompt caching

Use [ADR 0203](../adr/0203-native-prompt-cache-goals.md) and the
[comparison protocol](2026-12-15-native-prompt-cache.md) for the decision.
The default configuration retains the existing renderer. A rollout affects
admissions on the executing Node. It never changes a running Agent's prompt
contract. See the [local recovery, image and timing results](2026-12-16-native-cache-reuse.md)
for the rollout trade-offs.

## Inspect the executing Node

A Tenant administrator with budget management authority can select **Show
diagnostics** under **Prompt cache** in Tenant administration or request
`GET /api/tenants/{tenant}/cache-diagnostics`. The response is private and
has no storage lifetime in the browser cache. The same UTC date filters
apply to the CLI. Both date endpoints are inclusive. The default period is
30 days through today. A query may cover up to 180 days.

Operators can export the query, run it on an existing read-only connection
scoped to one authorized Tenant and pass the rows to the reducer. Keep the
scope set for the entire statement. Missing scope raises SQLSTATE `TS001`.
Deployment scope has no selected Tenant, so this query returns no rows.
The example assumes the operator's authorized read-only connection
already supplies the Tenant scope.
Never put the database URL, raw JSON rows or prompt material into an Issue.

```sh
set -o pipefail
filter='{"model":"reader","version":"1.0.0","agent":"author","purpose":"main","from":"2026-12-01","through":"2026-12-10"}'
aidash diagnostics cache --filter "$filter" | jq -er .cache |
  psql -X -qAt --set ON_ERROR_STOP=1 |
  aidash diagnostics cache --reduce
```

Use the optional `run` UUID to inspect a single Run. Omit `purpose` to pool
Main, Summary and Auxiliary. An individual attempt appears once, even
when a late settlement supplies its usage. Calls owned by a Node without
a Run count once toward Tenant, model and purpose totals. They have no
entry under a specific Run or Agent and are excluded by those filters.
A read count of zero is evidence.
A null rate indicates incomplete measurement or an empty denominator.
When the size of the gap is bounded, the report shows the possible range
from zero to full reuse of that allowance. Only the lower bound can certify
a provider rate. Conflicting counts invalidate the bound. A violation fails
preservation even if the prior bytes can no longer be reconstructed.

Read `previous_input` alongside `hit`, `reuse` and `preservation`.
It compares provider cache reads to the full preceding input in the same
request chain. For each pair, cap reads at the preceding input count,
sum the capped counts and divide by the sum of preceding inputs. Use
the recorded input even when a shorter prefix was eligible after a rewrite.
The unrounded target is 99.99% across the supported mix and for each
supported model. Subtract the numerator from the denominator to find the
observed shortfall on measured pairs. A known first request contributes
only to the other metrics. A missing predecessor, missing usage or an old
rollup without pair counts can leave this verdict undecided.

For example, two previous inputs of 10,000 tokens followed by 9,997 and
10,005 cache reads give 19,997 / 20,000, a miss. The five extra reads on
the second request cannot offset the loss on the first. Some reads may
come from a prior assistant reply or another matching input. Check the
independent `reuse` and `preservation` results before attributing the gap.

The first request has no prior output. A continuation needs an observed
prior output count, including an explicit zero. Missing evidence makes the
affected output or Summary total unavailable. The Dashboard shows
**Unavailable** and the CLI and API return `null`. This does not remove
known provider usage from the hit calculation.

The usage ledger outlives the prefix witness. After 30 days the retention
worker replaces detailed witnesses with daily sums. After 180 days the sums
expire. Deleting the owning Run cascades to its evidence. A witness records
a versioned Tenant MAC for each protected part. The report excludes MACs,
credentials, images and prompt text. A failed witness write leaves a coverage
gap. An unsuccessful lookup cannot turn a continuation into a first request.

## Exercise the local fixture

See the [paired fixture results](2026-12-15-native-prompt-cache-fixtures.md)
for the exact revision, both commands, measured overhead in input units
and the remaining quality failures.

Build the changed server binaries. Use a disposable database, a NATS fixture
and the loopback provider through the standard fixed-task runner. The runner
creates its own model registrations, so it pins their exact references only
when requested. Each output path must be new.

```sh
cargo build --locked -p aidash-server --bin manage --bin aidash
python3 scripts/evaluate-fixed-tasks.py deterministic \
  --binary target/debug/manage --server-revision "$(git rev-parse HEAD)" --task native-multi-call-results \
  --comparison projection --arm native --native-cache-candidate \
  --parallel 1 --skip-memory --output private/cache-candidate.json
python3 scripts/evaluate-fixed-tasks.py validate private/cache-candidate.json
```

Build `manage` in the clean instrumented control checkout and repeat with
its path in `--binary`, its full commit in `--server-revision` and a separate
output path. Omit `--native-cache-candidate` for that arm. Both invocations
use the same evaluator. The operator-supplied server revision, the SHA-256
of the executed copy and the evaluator checkout are distinct fields.

For a same-binary comparison, pass `--native-cache-original` to the
original V5 arm and `--native-cache-candidate` to the current V5 arm.
The two switches are mutually exclusive. Omitting both keeps the ordinary
control. The original records `adr0203-pilot/1`. The current candidate
records `adr0203-pilot/3` and uses ordinary image replay with service
instructions on demand. The evaluator still accepts archived
`adr0203-pilot/2` reports with batched image eviction. Each candidate
Main attempt must show V5 and the exact features for its profile.
The candidate checks the executing Node's Main
usage for revision 5 and a diagnostic. Compare the independent oracle,
attempt inventory, returned tool results and preservation. The local fixture
does not measure provider reuse or an actual cost improvement.

In this fixture alone, one UTF-8 byte of `message_text` is exactly one
synthetic token. Each element of `requests.synthetic_prefix` compares the
whole input with the preceding request of that Task. The first is `null`.
The common prefix plus `displaced` equals the previous length. The common
prefix plus `added` equals the new length. Both include framing and the
volatile suffix. To inspect a compaction, align the ordered request counts
with the Main attempts and their previous-attempt links first. Leave
ambiguous joins unmeasured. Compare the compaction step, input growth,
oracle and fixture charge across arms. These counts never enter provider
hit, eligible reuse or protected-byte totals.

### Verify recovery of a correction

First run the unchanged `tests/evaluation/corpus-context-recovery.toml`
on both arms. Its scripted Agent reads only the visible input. Record any
incorrect completions even when the Context Journal still holds the answer.
Keep that pair separate from the following opt-in retrieval check.

Before either arm, prepare one alternate corpus and freeze its digest and
the same four tasks for both. The alternate Agent searches for corrections
after the scheduled reads and writes. A search hit supplies a sequence and
a character offset relative to that single JSONL line. On older Nodes it
reads the beginning and can narrow a second search to that line. The
oracle, inputs, tool sequence requirements and step limits stay unchanged.

```sh
mkdir -p private
trial=$(mktemp -d private/cache-journal.XXXXXXXX)
cp -R tests/evaluation/. "$trial/"
sed 's/^fixture_agent = "constraint-tracker"$/fixture_agent = "journal-constraint-tracker"/' \
  tests/evaluation/corpus-context-recovery.toml >"$trial/journal.toml"
shasum -a 256 "$trial/journal.toml"
python3 scripts/evaluate-fixed-tasks.py deterministic \
  --binary target/debug/manage --server-revision "$(git rev-parse HEAD)" --native-cache-candidate \
  --corpus "$trial/journal.toml" --comparison projection --arm native \
  --task correction-mid-page --task relevance-visible-in-input \
  --task side-effect-ledger --task long-cache-ledger \
  --execution-seed 181 --parallel 1 --run-timeout 1800 --skip-memory \
  --skip-rust-evidence --output "$trial/candidate.json"
python3 scripts/evaluate-fixed-tasks.py validate "$trial/candidate.json" \
  --corpus "$trial/journal.toml"
```

Repeat for the instrumented control as above. Check the returned answer,
Journal operations and the receiver's ordered pairs of page reads and
ledger writes. Count late Memory extraction using the disposable database
after the Node exits. A Task identifier quoted inside an extraction is
untrusted data. Only the Memory attempt's source relation can assign the
charge. The fixed-task replay rejects ambiguous shared ownership. Use the
campaign scorer to account for shared calls once across Runs.

## Freeze a paid comparison before any dispatch

The scorer is offline. It does not submit requests, approve spending or open
files from the corpus. Obtain approval for both data disclosure and spend,
then use an authorized Native deployment with enforceable cost limits.
The historical fixed-task live command assumes per-Agent caps removed in
ADR 0141. Do not bypass that guard or use its reservations as a hard cap.
Retain a separate copy of the printed digest before collecting observations.

For the pilot/3 OCR comparison, freeze an `ocr_roles` map in the plan using
the exact Agent IDs from the Run inventory, for example
`{"reader":"ocr","conductor":"orchestration"}`. Unmapped Agents and
unowned calls stay in `unknown`. Inspect `ocr_by_role` by input size and
actual route for the pooled gaps to 95% hits and 99.99% previous-input
reuse. Use `cache_breakdown` for purpose and recorded `image_compaction`.
Missing eligibility counts distinguish absent diagnostics, unknown eligible
token counts and unknown read attribution. Keep independent delivery quality
at the Task level. Freeze image-cap experiments separately.

```sh
python3 scripts/native_cache_evaluation.py freeze private/plan.json private/frozen.json
python3 scripts/native_cache_evaluation.py ocr private/reference.json private/retrieved.json
python3 scripts/native_cache_evaluation.py score private/frozen.json private/results.json \
  --fingerprint "$FROZEN_SHA256" >private/report.json
```

Keep this material under access control. The fixture functions `plan()` and
`evidence()` in [the scorer tests](../../scripts/test_native_cache_evaluation.py)
give executable examples of the formats. They use invented identities and
counts and cannot serve as live evidence.

| Plan field                                                         | Required evidence                                                                                                                                                                                                                                                        |
| ------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `control`, `candidate`                                             | Two full Git revisions. Build each once and record the binary digest in the environment inventory.                                                                                                                                                                       |
| `configuration_sha256`, `environment_sha256`                       | Digests of the shared Agent, tools, Skills, budgets, provider pins, concurrency, runtime and environment inventories. Include the two rollout configurations as declared differences.                                                                                    |
| `stage`, `seed`, `concurrency`, `budget_nanocredits`, `exclusions` | Pilot or confirmation, balanced order seed, fixed load, authorized spending limit and reasons for any exclusions.                                                                                                                                                        |
| `routes`                                                           | Stable local labels with family, model ID and version, adapter, automatic, explicit or unsupported mode, and frozen integer nanocredits per token for uncached input, reads, writes and output. Declare permitted companion routes for independent calls or descendants. |
| `tasks`                                                            | Each task's workload, size, repeat count, independent unit, sampling stratum, input digest and independent oracle digest. The eight workload keys are defined in the scorer.                                                                                             |

Keep every scheduled slot in order in the results array. Copy the exact
`job`, `fingerprint`, `revision` and `input_sha256`. Record the Root Run in
`root` and every Run and Agent in `runs`. Reconcile `attempts` independently
against the full set of `records` from `aidash diagnostics evaluation`,
including failures, retries and children. Preserve dispatch order when
combining exports. The scorer checks each measured previous input against
its linked Usage Record, including the Model Call ID for Node-owned work.
Main and Summary must link to their latest dispatch in the same Run and
purpose. Run-owned Auxiliary work can have multiple independent roles.
Use `by_cause` and `by_observation` to localize losses. For Memory attempts with no owning
Run, supply a `memory_sources` map from attempt ID to the distinct
`source_run_ids` in the `memory_model_attempts` export. Include all sources
in the same Root Task inventory and charge each attempt once. Missing
or cross-task attribution prevents scoring. For every route, freeze the
exact `upstream_model` slug and `requested_route` tag from the dispatch
configuration. Set the tag to `null` when there is no pin. Include both
fields from the Usage Record even on a failed dispatch. The upstream
`provider_identity` describes the response and may be unavailable. Never
use a requested tag to assert which backend actually served a request.
Use the actual route for a companion.
A confirmed failure before any dispatch needs a `no_dispatch`
reason and a failed independent outcome. Capture first observation,
continuation, resumption or measured cross-Run reuse per attempt. Attribute
cross-Run tokens only with positive range evidence. A first request can
already have hits.

Read each arm's `targets` alongside the individual rates. A provider target
requires both the pooled result and each supported model to pass. The
preservation target requires every route, including unsupported modes.
A scheduled model with no dispatch stays in the report with insufficient
evidence. A successful Root Task requires an observed Main dispatch on the
declared route. A companion alone cannot substitute for that observation.
The `budget` verdict compares known charges from both arms with the
authorized cap. Missing amounts prevent a pass even when the known subtotal
fits. Use the deployment's spending gate before dispatch.

Verify delivery by retrieving the files. For OCR, provide ordered JSON arrays
with a nonempty string `page` and a string `text`. The unique identity includes
the immutable book version and physical page number. An independently
verified blank page has an empty string. Keep untranscribed pages pending.
The OCR command compares Unicode code points without normalizing text.
Fold the returned counts into the independent quality
record. Separately score required headings, tables, annotations, omissions
and additions using the frozen rubric. A failed page check disqualifies the
candidate. Record authorization violations, data loss, missing pages and
false completions even on interrupted tasks. Critical failures in either
arm disqualify the comparison.

For coding tasks, run the pinned container preflight with both reference
patches. The incomplete patch must return a full set of answers that
disagrees with the hidden expectations. An incomplete response, container
error or timeout cannot demonstrate that the grader catches the regression.

Use a distinct input inventory for confirmation. Freeze with
`--pilot private/report.json`, its canonical `pilot_sha256` and a
`sample_rationale` based on pilot variation. The sampling unit is an
independent book or Root Task. Keep all its pages, repeated runs and
descendants in one cluster. The first full 37-book pair is operational
evidence only. The scorer reports paired differences in percentage points,
resampling whole pairs within strata 10,000 times with a fixed seed.
It withholds bounds below 20 independent units or two units per stratum.
For constant paired scores, a conservative one-sided Hoeffding bound is
available for bounded measures. A degenerate CER sample cannot certify a
pass. Apply the three thresholds before rounding.

Actual cost uses provider charges once, including work that failed. Report
reference prices separately. Output already includes reasoning. Subtract
reads and writes from total input before pricing the remainder. No verified
completion or unknown charges leave cost per completion unavailable. Capture
elapsed milliseconds, provider milliseconds, optional active wall-clock
intervals for overlapping jobs, local processing microseconds without and
with the shadow observer, and incremental storage bytes. Time both local
paths against the same input without making a second inference. A zero
duration lacks the resolution to certify that comparison. Use a common
clock for the start and end of each active interval and record their
difference as elapsed time. Throughput requires complete, consistent
intervals within the declared concurrency of each arm. Overlapping jobs
share wall time. A p95 requires at least 20 verified durations per arm.

Compare the permitted routes under `arms.<arm>.by_primary_route`. Each
entry includes the same breakdown by workload. A Task belongs to the
route selected for its Root, including failed work, descendants and
companion calls. Each attempt uses the reference prices of the route
that handled it. The three `per_verified` values are actual nanocredits,
input plus output tokens and reference nanocredits. Unknown totals and
groups without verified completions have no corresponding quotient.

Check `reuse_limits` for the supported pool and each supported model.
At fixed input sizes a pair can reuse at most the smaller of its two
inputs. The sum of these maxima divided by the sum of preceding inputs
is `previous_input_ceiling`. A value below 99.99% rules out reaching
that target at these sizes even with perfect routing. The token count
`shorter_input_loss` is the part forced by shrinkage. Treat the
`remaining_loss` as unattributed until the dispatch evidence explains it.

`previous_input_gap` and `hit_gap` count the additional reads needed
at the observed denominators to reach 99.99% and 95% respectively.
`reads_needed_beyond_previous_input` gives the minimum reads the 95%
target requires beyond even perfect reuse of the preceding inputs.
Those reads can include hits on the first dispatch. The counts alone
cannot identify which tokens were reused. Missing counts leave the
affected values unknown. Never add calls or retain useless context to
change the ratios.

Compare `first_main` for short coding tasks. Its totals cover Root Main
attempts labelled `first`. A first observation can already hit a cache.
Compare provider time over all jobs and completion latency over verified
jobs. Check the scheduled and verified counts alongside those times.
The separate `by_route` token rates attribute each request to its own
route. Keep deployment restrictions in force regardless of the results.

### Plan storage before expanding a pilot

Use provisional limits of 4 MiB per 1,000 new attempts with detail and
2 MiB per 1,000 new daily groups. Check both limits before expanding a
route. Group counts matter because many unrelated short Runs can each
create a daily row. Investigate growth instead of dropping attempts.

The local PostgreSQL 17 sizing exercise used disposable tables with the
same column types and indexes. For each history length, 1, 16 and 1,024
items, it inserted 1,000 copies of a synthetic adapter witness with
distinct attempt links. Detail and the two additional Usage Record indexes
grew by 2,007,040 bytes. In a separate test, 1,000 daily
groups of 1, 75 or 512 observations grew by 1,531,904 to 1,540,096 bytes
including indexes. The limits allow for variation in payloads and index
occupancy. The tests also bound serialized witnesses and representative
daily counters to 4 KiB each.

Measure growth against empty relations with the same indexes. Include
TOAST and subtract the initial size. Size the Usage Record indexes for
the lifetime of that ledger. They outlive the 30-day detail window.
Measure write-ahead logs, replication, backups and table bloat separately.
The local figures exclude them.

## Rehearse an upgrade with a pending Run

The paired evaluator uses one checkout for its settings and migration
files. `--server-revision` identifies the executable used by an arm.
For the upgrade test, use a separate disposable database and keep each
executable with its own settings root and migration tree.

1. Start from the pre-cache revision. Set `core.base_dir` to its
   `server` directory and pass its `server/migrations` directory to
   `manage migrate --migrations-dir`. Check that both cache tables are
   absent. A newer schema invalidates the starting point.
2. Start a Native Task with a tool approval. At the pending decision,
   record the Run ID, revision and first Usage Record. Stop the old Node.
3. Switch both paths to the candidate checkout. Keep the database,
   identity, recovery directory and salt keys. Migrate as the owner twice.
   Verify that each new migration applied once and the second invocation
   applied nothing.
4. Restart with the pilot enabled for the fixture model. Approve the
   original tool call. Verify the same Run and first attempt, the original
   rendering, the delivered answer and a gap for the missing predecessor.
   A fresh Run on the selected model should use V5 and link its second
   dispatch to its first. Compare the Tenant report with the CLI export.

## Roll out and roll back

Apply migrations first. Keep all workers that may resume a new Run capable
of reading its pinned revision. Begin with measurement only. Then try the
development fixture, an approved OCR pilot and individually validated
routes. Configure the executing Node with an exact model reference.

```sh
export AIDASH_NATIVE_CACHE_ROLLOUT='[{"model":{"id":"reader","version":"1.0.0"},"features":{"rendering":true,"exposure":true,"model_calls":true,"tool_results":true,"images":null,"on_demand_service_guidance":true}}]'
```

- `rendering` selects Native V5. `exposure` permits in-history exposure only
  after the route also passes ADR 0188. Keep the compatibility path until
  tool correctness and cache reuse are both demonstrated.
- `model_calls` isolates independent judgment and Memory contexts.
  `tool_results` enables compact previews and references to equal, visible,
  versioned reads. Every repeated read still executes under current authority.
- Leave `images` null or omit it and omit `batch_image_eviction` for ordinary
  replay. This removes the pilot count cap.
  ADR 0208 can still evict older images when a route limit binds. A short
  trial without compaction cannot establish long-document reuse.
  Model, context, memory and authorization limits still apply. For existing
  rollout entries remove both overrides before admitting new Runs. Running
  agents retain their pins.
- For the constrained comparison in #1761, setting `images` to 1, 2, 4
  or 8 enables the count cap alone. No token estimate of an image lowers it
  ([ADR 0245](../adr/0245-provider-responses-are-the-only-context-and-output-limits.md)).
  Start with at most four images. Compare all four caps on the same
  route for visual quality, cache reads and total cost before choosing a
  product default. Record ordinary replay separately as a control.
- With `images`, set `batch_image_eviction` to apply the
  [ADR 0208](../adr/0208-images-the-model-was-shown-stay-in-the-runs-history.md) quarter rule on overflow.
  It never removes additional audio. This can leave fewer images than the cap.
  Compare page fidelity and later retrieval before adopting it.
- With `rendering`, set `on_demand_service_guidance` to send the
  constant service guidance in trusted step requirements when a listing
  exists. Service names and descriptions stay in request-local data.
  Discovery, consent and use checks still run.
- Optionally set `compaction_tokens` to a positive threshold selected from
  matched quality and cost data. It can only lower the registered trigger.
  Reply Room, staged recovery and current access checks remain in force.

To roll back one feature, remove that key and any dependent setting.
An invalid combination leaves a new Run on the control rendering.
To roll back the whole selection, remove the route entry. Verify a fresh
admission and resume a pre-change Run. Keep its original renderer and salt
key available. An unknown key, invalid persisted revision or failed access
check must never cause unsalted or unauthorized dispatch. Never warm a
cache, extend a media grant, change the task mix or add instructions to
Agents to influence the score.
