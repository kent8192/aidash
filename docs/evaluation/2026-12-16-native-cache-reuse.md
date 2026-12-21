# Native prompt reuse checks, 16 December 2026

These checks cover request construction, recovery and local overhead. All
providers in these checks were local fixtures. None measures a production
cache hit, transcription quality or a bill. Keep rollout disabled pending
provider evidence and the remaining [runbook](native-cache-runbook.md)
gates.

## What the denominator measures

For linked Main requests, credit at most the previous input for each
observed cache read. Divide the sum of credits by the sum of previous
inputs. An initial request has no predecessor. The separate hit rate
includes initial requests and new input. For example, the three-request
Plan fixture uses one session, routing key and tool namespace through
two lookups and a final answer. It supplies 59,994 reads against 60,000
previous tokens (99.99%) and 93,000 total tokens (64.51%). Passing the
first gate does not guarantee the second. Missing usage cannot establish
a pass.

## Ordered image transport

The local server accepted uploads through Node Drive, then a Native Task
read images through the Thread file tool. A loopback endpoint checked the
ordered PNG digests against the inputs. We compared the submitted history
before substituting synthetic usage. The byte share below counts whole
unchanged messages from the beginning of the canonical message array,
divided by all previous message bytes across linked requests. It gives
large images more weight than small text messages. It is not a token rate.

The first capture check assumed absent images where the wire used null.
After correcting the check, the first comparison still found five rewrites
at both 4 and 8. The 10% history budget only held three older images.
Evicting one from four on overflow left no space for the next page. The
candidate (9512a69ed1) frees at least two slots on that overflow when batching is
enabled. Current intake retains priority. The audio guard still applies.

| Nine images in one Task | Rewrites before → after | Image appearances before → after | Previous message bytes kept before → after |
| ----------------------- | ----------------------: | -------------------------------: | -----------------------------------------: |
| Cap 1                   |                   7 → 7 |                          17 → 17 |                              8.85% → 8.84% |
| Cap 2                   |                   6 → 6 |                          24 → 24 |                            12.55% → 12.54% |
| Cap 4                   |                   5 → 3 |                          30 → 27 |                            23.91% → 52.07% |
| Cap 8                   |                   5 → 3 |                          30 → 27 |                            23.91% → 52.07% |

Nine deployments covered 18 Tasks and 126 requests. All 108 selected
images arrived in order. The head never changed. Every protected byte
matched (203,212,364 of 203,212,364). Protected bytes exclude permitted
history replacements. Three separate three-image sequences per arm at
cap 4 or in the V4 control needed no rewrites.

A separate comparison with ordinary replay in V4 and V5 covered eight
Tasks, 44 requests and 36 selected images. All 166,707,901 protected
bytes matched. Both nine-image sequences kept 100% of previous message
bytes and sent 45 image appearances each. Keep ordinary replay where it
fits. A smaller history reduces repeated image traffic at the expense of
earlier context. Check retrieval and transcription before enabling it.

## Paired recovery

Server `e8bea952bf`, controller `b0a3d6fd7e`, fresh PostgreSQL 17 and
NATS per deployment. Each arm ran the same 20 Tasks through HTTP. The
table reports fixture input units across all attempts, including auxiliary
work. The later image change does not participate in these text cases.

| Cases             | Verified per arm | Attempts per arm |         V4 | Original V5 | Candidate V5 |
| ----------------- | ---------------: | ---------------: | ---------: | ----------: | -----------: |
| Sanity            |              1/1 |                2 |     25,302 |      25,882 |       25,310 |
| Ordinary recovery |             7/15 |              307 | 44,598,111 |  44,669,642 |   44,597,649 |
| Journal recovery  |              4/4 |              249 | 43,484,026 |  43,557,020 |   43,484,742 |
| Total             |            12/20 |              558 | 88,107,439 |  88,252,544 |   88,107,701 |

The candidate removed 144,843 units compared with original V5 and added
262 over V4. Retained calibration failures include missed corrections
and a false completion on the hidden regression. No arm fixed those
failures. The fixture returned zero cache reads. See the
[fixture notes](2026-12-15-native-prompt-cache-fixtures.md) for scope.

The 75-page ledger produced 150 ordered receipts through three compactions.
A Run-only check missed a late Node-owned Memory attempt. After settlement,
the Tenant and purpose totals included 153 Main and one auxiliary attempt.
The previous-input denominator for Main was 39,448,831. Admin API and CLI
agreed across 12 comparisons. Tenant access to the Admin view returned 403.

## Local timing

An instrumented thin-LTO release build of `e8bea952bf` ran with the
`b0a3d6fd7e` controller. Each of six blocks used one permutation of the
three modes. Each mode ran five repetitions of both
`native-multi-call-results` and `structured-data-overdue-totals` on a fresh
stack per block, sequentially. All 180 Tasks passed. The diagnostics-off
control produced the expected missing-diagnostic error from the evaluator.
No scored deployment was retried or dropped.

Local time runs from Thinking dispatch through settlement, excluding
the inference and progress span and adding back serialization. It includes
the previous attempt lookup and the writes. Wall time includes the fixture
response. Throughput is Tasks divided by summed Task wall time. The p95
uses nearest rank.

| Diagnostics | Main calls | Mean local ms/call | Median Task ms | Task p95 ms |
| ----------- | ---------: | -----------------: | -------------: | ----------: |
| Off         |         90 |            148.727 |      3,124.415 |   5,860.157 |
| Sequential  |         90 |            150.727 |      3,101.417 |   5,850.180 |
| Overlapped  |         90 |            149.704 |      3,089.366 |   5,844.733 |

Overlapped versus off met the observed limits for local time (+0.657%
against +3%), median (−1.122% against +5%), exploratory p95 (−0.263%
against +10%) and throughput (+0.892% against a maximum 5% loss).
Paired local changes ranged from −4.10% to +6.12%. The two-sided
sign-flip test on the six block differences gave p = 0.6875 across
64 assignments. These measurements cannot establish equivalence or
predict production latency. Earlier development configurations exceeded
the local limit (+3.000663% and +3.518186%).

Before scoring, two setup probes exposed an executable path mismatch
and a per-deployment Compose label difference. A third validated all
modes. The original scorer failed on two floating-point durations in
the throughput ratio. Converting each to a fraction before division
preserved all measurements, thresholds and assignments.

## Local evidence fingerprints

These SHA-256 digests identify local records. Input files and individual
request payloads are excluded from the repository.

| Record                   | SHA-256                                                            |
| ------------------------ | ------------------------------------------------------------------ |
| Paired recovery manifest | `8e275d836eb7ef1a2413213daf7bc0aa82a1aa23a8605534e703985f139ff72a` |
| Initial transport plan   | `64dff71b90ec3012450c1bc4cfad8f7af4703a7ff52e8c662169522e933aac1c` |
| Revised transport plan   | `4cd474fc6e8eab32e1b65616023781760e5d337cb98feb1e4e44abc5c406f69f` |
| Ordinary replay plan     | `e7ee1725dbb2d54a2e2b1d14881ddd99c96369f4bd060146d75cdd7435343fed` |
| Release timing plan      | `c0933a140bff6468032127eeeb5e3d64d362d747b67170a9f72ad6fa7a7e33f9` |
| Instrumented executable  | `63a349384eab04ba15521fdf1293162af885559d9d581499c5134c27e8a476db` |
