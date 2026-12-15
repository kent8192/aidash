# Native Prompt Cache Implementation Plan

**Goal** — Demonstrate at least 95% Prompt Cache Hit Rate and 99% Prefix Reuse Rate overall and by supported model, plus 100% Prefix Preservation Rate for all Native models while preserving task quality, autonomy and cost.

**Architecture** — Compare the input a provider adapter prepares with the prefix that should survive. Keep diagnostic evidence independent of settlement. Pin rendering and rollback choices on admission.

**Tech stack** — Rust 2024, Reinhardt ORM and migrations, PostgreSQL, Python evaluation tools and the web Dashboard.

**Spec** — [ADR 0203](../adr/0203-native-prompt-cache-goals.md) and [domain glossary](../../CONTEXT.md). Implementation and live acceptance are tracked separately in [#1757](https://github.com/kent8192/aidash/issues/1757).

For the fixture, manifest format, report filters and staged rollback, see the [operator runbook](native-cache-runbook.md).

## GitHub tracking

Use one parent Issue for the three targets, comparison manifest, evidence by revision, rollout status and unresolved shortfalls. Create one child Issue for each numbered phase. Each child inherits the ADR constraints and records its dependencies, scope, prohibited changes, acceptance tests and evidence. Split reviewable PRs within a phase when needed. Completing the eight phases alone does not certify any target.

## Execution order

Complete phase 1 before measuring changes. Phase 2 provides the rendering contract for phases 3–6. Phase 7 can consume the phase 1 reporting contract in parallel. Integrate every phase before phase 8. For each deliverable, reproduce the relevant failure, implement the smallest change, run the same check and a normal-entry-point scenario, then commit separately. Record the revision and marginal effect after each phase.

### 1. [#1758](https://github.com/kent8192/aidash/issues/1758) Establish measurement and a control

- [ ] Extend `crates/aidash-domain/src/provider/usage.rs` and the execution app with a Tenant-scoped Cache Diagnostic keyed by Inference Attempt. Add a Reinhardt migration and retention checks for 30-day detail and 180-day daily aggregates, respecting earlier deletion. In `server/src/apps/execution/tests/postgres/inference_usage.rs` prove that a diagnostic write failure leaves usage and charging intact.
- [ ] Extend `scripts/fixed_task_evaluation.py` and its tests. Keep the existing per-call reuse statistic separate. For each metric, sum the numerator and denominator before dividing. Verify 6,000 / 20,000 = 30% after an unintended rewrite. With 95,000 reads, 100,000 inputs and 1,000 additional inputs at most, the lower bound is 95,000 / 101,000. An unbounded gap or empty denominator cannot certify a pass.
- [ ] Run `python3 -m unittest discover -s scripts -p 'test_fixed_task_evaluation.py'`. Require passing assertions for missing fields, zero reads, late reports, retries, duplicate settlement and proven pre-dispatch rejections. Freeze the unoptimized control and capture it through the same measurement path. Document any instrumentation-only differences.

- [ ] For each eligible comparison, test provider misses separately from Harness errors. An intact 20,000-token eligible prefix with only 6,000 attributable reads has 100% preservation and 30% reuse. If a legitimate rebase makes 8,000 of those tokens ineligible, 6,000 attributable reads give 50% reuse. Keep all actual input in the hit denominator. Report an empty comparison set as unavailable.

### 2. [#1759](https://github.com/kent8192/aidash/issues/1759) Preserve model-visible input

- [ ] In `crates/aidash-domain/src/projection/native.rs` and `crates/aidash-integrations/src/inference/responses.rs`, pin the new rendering for new admissions. Compare the protected prefix after adapter transformations on every Native route. Sum the byte lengths of identical leading portions and divide by the sum of required prefix byte lengths. Fail on any unexpected divergence before rounding. Missing comparisons cannot prove perfect preservation. Verify old rendering fixtures on resume.
- [ ] In `crates/aidash-harness/src/agent/tests/native.rs`, vary the clock, remaining budget and current summary. Require unchanged protected bytes. Mutate an earlier item and require a detected divergence. Rotate the HMAC key and require separate classification. Compare different Tenants and require isolated identities.
- [ ] Instrument append work at increasing history lengths. Assert zero additional full history scans on ordinary appends and no diagnostic inference.

### 3. [#1760](https://github.com/kent8192/aidash/issues/1760) Append exposure and state changes

- [ ] Exercise Load, Unload, reload and a budget crossing in `crates/aidash-domain/src/exposure.rs` and `crates/aidash-harness/src/agent.rs`. On approved routes, only the crossing may rebase the head. Assert that an unloaded tool cannot execute even if its definition remains visible.
- [ ] Replay the observed third-call change with controlled inputs. Compare instruction, tool, index, Skill and history digests. Establish the first actual difference before attributing a cause. Keep the existing fallback on routes without successful probes.

### 4. [#1761](https://github.com/kent8192/aidash/issues/1761) Bound tool output, images and compaction

- [ ] Test unchanged and revised file reads, authorization loss and a prior result removed by compaction. Require fresh authorization and a visible identical full result before emitting a reference.
- [ ] Run a two-page visual comparison followed by forced compaction. Require stable image order and versions, then references and available notes. Verify authorized retrieval, denial after revocation and no duplicate image storage for diagnostics.
- [ ] Compare deterministic compaction timing against the control within Reply Room. Record lost prefix tokens, input growth, quality and cost. Preserve the initial context where feasible.

- [ ] Start the image pilot with at most four recent images and at most 10% of the available input context, whichever binds first. Trigger explicit image compaction on overflow. Compare caps of 1, 2, 4 and 8 under the same context budget. Measure visual fidelity, cache reads and total cost before selecting a product default. The pilot cap governs retained history, not whether an authorized new page may be read.

### 5. [#1762](https://github.com/kent8192/aidash/issues/1762) Separate Model Call purposes

- [ ] In `crates/aidash-harness/src/agent/{completion,auxiliary}.rs`, repeat a Goal judgment with new evidence. Test that the judge sees the correction and ignores instructions embedded in evidence. Compare repeated judgments with each other and keep Main and Memory roles separate.
- [ ] Verify Summary reuse against the authorized folded history. Preserve independent decision contracts. Replace a deterministic check only after a parity test over its accepted and rejected inputs.

### 6. [#1763](https://github.com/kent8192/aidash/issues/1763) Recover routing and history

- [ ] In `crates/aidash-integrations/src/inference.rs` test Worker takeover, disconnect, interrupted response, long wait and route fallback. Require stable routing for an unchanged retry, distinct attempts, one accepted history item and no keep-alive inference.
- [ ] Restart under a new binary with a pinned old Run. Reject unsafe reconstruction, classify compatible recovery and respect provider pins, residency and retention requirements.

### 7. [#1764](https://github.com/kent8192/aidash/issues/1764) Expose the evidence

- [ ] Extend `server/src/apps/operations/services/diagnostics.rs` with a shared report for API, CLI and Dashboard. Compare identical model, Agent, Run, purpose and time filters against phase 1 totals. Show unknowns separately and deny cross-Tenant reads. Verify no raw input in responses, logs or federation traffic.

### 8. [#1765](https://github.com/kent8192/aidash/issues/1765) Confirm and roll out

- [ ] Freeze the comparison below. Run structural tests in ordinary CI, including adapter fixtures, incremental work, Tenant isolation and recovery. Keep paid provider experiments separate. Use the normal Agent entry point for acceptance. A direct provider probe only checks route capability.
- [ ] Measure current behavior, shadow locally without extra provider requests, then progress through development, OCR rig, validated routes and new Native admissions. Rehearse independent rollback of images, exposure, rendering and Model Call changes. Resume an existing Run after rollback and verify its pinned contract.

## Comparison protocol

Freeze a manifest before observing results. Include revisions, input digests, task mix, model versions, routes, configurations, budget, concurrency, environment, validation rules, repeat schedule and exclusion reasons. Start with Luna and DeepSeek. Cover automatic and explicit caching across representative adapters. Record unsupported modes separately.

| Workload         | Independent evidence                                                  |
| ---------------- | --------------------------------------------------------------------- |
| Real OCR         | Original page identities, delivered files and reference transcription |
| Long coding      | Tests after repeated edits and reads                                  |
| Short coding     | Correct patch and first-request cost                                  |
| Research         | Required evidence and source fidelity                                 |
| Multi-Agent      | Root and descendant results without prescribed delegation             |
| Dynamic Exposure | Correct tools and Skills across changes                               |
| Context Recovery | Journal reads, correction retention and the 75-page long-cache-ledger |
| Goal Evaluation  | Repeated independent judgments against known outcomes                 |

For the 95% decision, pool tokens across the predeclared mix and separately for each supported model. Also publish the unweighted mean of the eight workload hit rates as a diagnostic. If a workload rate is missing, flag the mean as incomplete. Do not silently redistribute its weight.

Run small live cases at least five times per arm and medium cases at least three. Progress from a few OCR pages to one representative book and then the existing 37-book workload. Start with one full run per arm. Report that pair as operational evidence only. Additional confirmation requires a declared repeat rule. Distinguish first observations, continuation, cross-Run reuse and resumption. Do not infer an empty cache from a first observation.

Verify OCR character error rate against ground truth and use a preselected stratified sample elsewhere. Check page coverage, order, duplicates, headings, tables, notes, additions and actual retrieval of delivered files. Report completion, delivery and correctness separately.

### Quality decision

Use an independent pilot to estimate variability and freeze the confirmation sample size, sampling unit, pairing, scoring rubric and confidence procedure before the confirmatory runs. Preserve dependence between pages of a book and between attempts of a Run. Pilot repeats are minimum exploration counts. A lone book pair cannot establish population-level noninferiority.

Use one-sided 95% confidence bounds for candidate minus control, in percentage points. Apply thresholds before rounding.

| Measure                             | Required bound                |
| ----------------------------------- | ----------------------------- |
| Independently verified task success | Lower bound strictly above −5 |
| OCR character error rate            | Upper bound at most +0.2      |
| Structural fidelity                 | Lower bound at least −1       |

Reject any observed authorization violation, data loss, missing required page or false completion regardless of averages. Withhold a pass if evidence is insufficient. Report the actual error counts with the confidence bounds.

### Cost and performance

Charge all cache reads and writes, uncached input, output and reasoning without duplication, including Summary, Auxiliary, retries, failed work and descendants. Divide by independently verified completions. Report actual charges, usage and estimated equivalents separately. Report a separate verdict for cache rates, token efficiency, actual charges and reference-price equivalents. Freeze the reference prices in advance. Unknown charges remain unknown even if token efficiency improves. No verified completion means no cost-per-completion pass.

Provisional limits versus control are +5% median completion time, +10% p95, 5% maximum throughput loss and +3% local processing time from diagnostics. Separate provider latency. Withhold unsupported tail claims. Measure added storage per 1,000 attempts, enforce bounded records independent of history length and verify expiry. Choose a capacity limit after measurement.

Publish pass, miss or insufficient evidence for each target. Separate Harness loss, provider misses, necessary new input, authorized rewrites and unknowns. A 93% hit rate remains a miss even with 99.8% reuse and 45% lower cost.

## Review focus

1. Phase 1 must never certify missing input as zero.
2. Phase 2 must catch a provider adapter changing previously stable input.
3. Phase 4 must never restore revoked images from history.
4. Phase 5 must isolate judge instructions from untrusted transcripts.
5. Phase 6 must charge retries once each without appending duplicate answers.
