# Plugin benchmark acceptance

Run the original Plugin benchmark against the completed refactor on the
Mac Studio before declaring the replacement ready. This is an acceptance
plan. A design review, setup check or replay of a previous trial cannot
establish a passing result.

## Before removing the existing execution path

Identify the original driver, inputs, instructions, model and route,
time and spend limits, scoring procedure and comparable baseline. Record
the source revisions and digests of the driver, inputs, instructions,
evaluator and measured baseline outputs. Preserve the old run's settings,
admitted work, elapsed time, cost, score and outputs separately from the
new trial. If a compatible measured baseline is missing, run the old
entry point and capture one before removing it.

Before deletion, record the page coverage, quality, total cost and
minimum independent contributions required to pass. Define how to count
work that reaches the delivered Plugin. Exclude judgment, empty Runs
and duplicate work from that count. Freeze these thresholds with the
baseline. Every check below is required to pass:

- Account for 100% of the expected books and physical pages once in the
  delivered work, with zero omissions and zero synthetic uniform-page
  citation anomalies (such as citing the same page number across unrelated
  books).
- Require substantive reading depth and breadth in the Goal and evaluator:
  at least 30 source-backed claims per book, at least one claim from every
  chapter, preserved preconditions and numeric thresholds, and recorded
  model-read source bytes in `Run Activity` distinguishing pages read by a
  model from pages merely hashed by a script.
- Pass the original evaluator with output quality at or above the frozen
  measured baseline thresholds (book claim source-backing rate >= 91.9% and
  synthesis rules >= 50%) computed directly by the verification script,
  plus adversarial MCP tool probes (Japanese negative accounting notation
  such as `△120億円` / `▲`, Japanese domain terms present in the corpus and
  rejection of gibberish deliverables). Any unmeasured metric must be
  reported as `unverified` and cannot pass the quality gate.
- Configure Task `max_concurrency = 1024` (and cluster Worker Slot ceiling
  `1024`) for the Plugin benchmark so Agents scale dynamically with load
  from initial participants up to 1,024 concurrent Slots and back down to
  zero via KEDA.
- Keep total cost, including Goal judgment and retries, within the
  calibrated budget ceiling (calibrate full-reading token ceilings on a
  3-book trial before running all 37 books when baseline ceilings came from
  an incomplete run).
- Reflect distinct, useful contributions from at least two non-judge
  Runs traced into the final delivered Plugin contents.
- Fetch the delivered Plugin from its pinned Artifact, promote/enable it in
  the Tenant Registry, load it in isolation and run its Skills and MCP
  tools on the intended workflow.
- Preserve all committed progress on Pod loss, execute external actions
  without unintended duplicates, settle charges without double billing
  (reconciling reservations, actual usage, retries, late receipts and
  Goal judge charges from the database rather than constants) and verify
  Kubernetes scale-out, scale-in, scale-to-zero and wake-up.

Missing evidence or mismatched conditions leave the comparison
unverified. Keep the original scoring procedure intact.

Preserve the workload and evaluator. Document the minimum driver changes
needed to submit the same request and read the results through the new
public interface. Do not supply a solution, division of work, batch
assignment, instruction to skip LLM reading ("without calling the LLM
page-by-page") or hidden test answers to the Agents. Never intervene
manually in the database or Task conversation during a scored run. Keep
credentials and private inputs outside the repository.

## Regression checks before and after replacement

Before deleting a shared path, record the existing test name, source
revision and behavior that must survive. Cover cross-Workspace isolation,
late usage settlement, secret handling, Egress shutdown and SSO. Include
shared scripts and Duty processing. Run the corresponding checks on the
replacement and report their results separately from the benchmark score.

## Evidence from the final revision

Record the revision, environment, configuration, cluster capacity,
identities of admitted Tasks and Runs, start and stop times, costs and
output versions. Separate setup, probes, scored work and disruption tests.
Keep failure injection separate from the timed comparison unless the
original protocol includes it.

| Check                    | Evidence required                                                                                                                                        |
| ------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Input coverage           | Reconcile every expected book and physical page from the frozen input list against the actual outputs. List gaps, duplicates and failures. No omissions. |
| Autonomous collaboration | Show how Agents discovered, divided and integrated the work from the shared Goal. No preassigned work graph.                                             |
| Plugin delivery          | Fetch the delivered version from the product, check its identity, load it and exercise the intended workflow.                                            |
| Quality                  | Apply the original evaluator. Trace methods from source material to actual Plugin behavior and inspect the resulting work. Report missing links.         |
| Kubernetes               | Record demand, desired and ready Workers, effective Slots, queue delay and progress through scale-out, scale-in, zero and restart.                       |
| Recovery                 | Remove a busy Pod. Demonstrate that a Run resumes without losing committed progress or duplicating an external effect.                                   |
| Work Claims              | Exercise expiry without cleanup, the maximum holding period and a stale completion. Verify that a peer can continue.                                     |
| Billing                  | Reconcile reservations, actual usage, retries, late receipts and judgment costs. No duplicate charges.                                                   |
| Comparison               | Report elapsed time, cost and output quality side by side for the baseline and the new trial under matched conditions. Identify any incomparable result. |

Give each check a result and evidence reference. Keep an unverified result
distinct from failure. Report the original score separately from additional
operational checks. A structurally valid Plugin alone does not demonstrate
that the requested workflow works.
