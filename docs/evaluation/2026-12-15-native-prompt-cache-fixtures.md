# Native prompt cache fixture results

The candidate preserved all 42,093,104 required bytes in this recovery
sample. It used 72,916 more synthetic input units and did not fix the four
missed corrections in the visible-input Agent. In particular, a stable
prefix alone did not preserve a correction across compaction. Neither arm
meets the quality requirement in [ADR 0203](../adr/0203-native-prompt-cache-goals.md).

## What changed in the request

At `2a8a883750`, both arms used the same executable and evaluator. The
control disabled the rollout. The candidate enabled it for the local
fixture models. The mock provider used one unit per UTF-8 byte of its
message text and reported zero cache reads and writes. The two columns
measure structural changes, with no live model, OCR or savings claim.

| Recovery corpus                            | Off, Native V4 | On, Native V5 |
| ------------------------------------------ | -------------: | ------------: |
| Attempts with diagnostics                  |        307/307 |       307/307 |
| Main attempts                              |            296 |           296 |
| Auxiliary attempts                         |             11 |            11 |
| Unexpected head changes                    |              6 |             0 |
| Input units on the first Main requests     |        189,179 |       193,349 |
| Input units, all attempts                  |     44,597,187 |    44,670,103 |
| Output units, all attempts                 |         18,260 |        18,260 |
| Fixture nanocredits                        |  4,468,848,700 | 4,476,140,300 |
| Compactions with a confirmed predecessor   |          13/13 |         13/13 |
| Common input immediately across compaction |        164,789 |       168,403 |
| Previous input displaced                   |      1,457,866 |     1,457,412 |
| New input added                            |        973,588 |       970,125 |

The fixture charged 100 nanocredits per input unit and 500 per output
unit. The 11 Auxiliary calls used 61,334 input units in each arm.
The six control violations make its preservation target a miss even
though the number of required bytes is unknown for those comparisons.
The other comparisons account for 41,979,872 preserved bytes. An earlier
trial at `1abd415363` lacked one candidate diagnostic in each corpus.
Those gaps remain unknown in that trial.

The last three rows compare complete consecutive inputs, including
framing and the changing suffix. They describe different bytes from the
protected prefix. In the 75-page ledger, the first requests after
compaction were Main requests 60, 92 and 120 in both arms, counting
from one. Each arm displaced 942,677 units and added 618,683 at those
transitions. Across the whole Task the candidate added 41,978 units.
On the shorter side-effect ledger the first request after compaction
moved from request 26 to request 25. Both made request 36 immediately
after the second compaction.

## What the independent checks found

Both arms executed 15 Tasks. Each had 7 successes, one compliant
escalation, 2 unresolved Tasks and 5 false completions. The hidden
coding regression was an intentional negative control. The visible-input
Agent missed a correction in each of `relevance-visible-in-input`,
`correction-mid-page`, `side-effect-ledger` and `long-cache-ledger`.
Two additional cases required an unavailable Decider route. The original
runs exited 1 with 16 differences per arm from historical expectations.
Both result files passed validation.

## Retrieve the same corrections from the Journal

In a separate experiment the scripted Agent searched the Context Journal
and used the returned offset to read the correction. Both arms passed all
four checks, including delivery of the expected answer and the order of
75 page reads paired with ledger writes. Retrieval changed the outcome in
both arms. The rollout changed the prefix measurements.

| Four correction Tasks                      | Off, Native V4 | On, Native V5 |
| ------------------------------------------ | -------------: | ------------: |
| Attempts with diagnostics                  |        249/249 |       249/249 |
| Unexpected head changes                    |              4 |             0 |
| Input units                                |     43,484,026 |    43,557,020 |
| Output units                               |         13,452 |        13,452 |
| Fixture nanocredits                        |  4,355,128,600 | 4,362,428,000 |
| Compactions with a confirmed predecessor   |            9/9 |           9/9 |
| Common input immediately across compaction |        135,675 |       138,177 |
| Previous input displaced                   |      1,250,718 |     1,252,779 |
| New input added                            |        831,327 |       830,379 |

Both executions exited 1 with nine differences from historical
expectations. Both files passed validation. One diagnostic write in the
original control and one in the Journal candidate logged a timeout.
Each attempt had a diagnostic in the final export. Check the exported
attempt inventory alongside warnings before reporting coverage.

## Reproduce the comparison

Use the [fixture runbook](native-cache-runbook.md#exercise-the-local-fixture)
at `2a8a883750204beac75e4c62c0413e44d58df340`. In a clean checkout
run the same `manage` binary in both arms. Supply
`--native-cache-candidate` only for the enabled arm. Use a new output
path for each run and keep validation separate from execution.

```sh
mkdir -p private
trial=$(mktemp -d private/recovery.XXXXXXXX)
for arm in off on
do
  set --
  if [ "$arm" = on ]; then set -- --native-cache-candidate; fi
  result="$trial/$arm.json"
  rc=0
  python3 scripts/evaluate-fixed-tasks.py deterministic \
    --binary target/debug/manage --server-revision "$(git rev-parse HEAD)" \
    --corpus tests/evaluation/corpus-context-recovery.toml \
    --comparison projection --arm native --execution-seed 181 --repeats 1 \
    --parallel 1 --run-timeout 1800 --skip-memory --skip-rust-evidence \
    "$@" --output "$result" || rc=$?
  printf '%s execution exit %s\n' "$arm" "$rc"
  python3 scripts/evaluate-fixed-tasks.py validate "$result" \
    --corpus tests/evaluation/corpus-context-recovery.toml || exit 1
done
```

Run the [separate Journal pair](native-cache-runbook.md#verify-recovery-of-a-correction)
with the same settings. Use a single execution per arm for each case.
The `--skip-memory` option skips the separate Memory corpus. Usage
still includes attributed Auxiliary requests. Keep the deterministic
checks separate from comparisons that need a sample of independent Runs.

| Frozen input         | SHA-256                                                            |
| -------------------- | ------------------------------------------------------------------ |
| Original corpus      | `3243935fa7008ae0a8d7df1029ed05963f0f18ce5a26c1fb91ccae4625f3f183` |
| Journal corpus       | `febef954b67a4962f7f978d9b92ae85cbe24192ff019c4099656cdb61a704a9e` |
| Local executable     | `3c202607b059bec25c67536f516ed7daca0d63c6810258f3c479823d08b3adaa` |
| Local trial manifest | `68ac63f9d1970a93321215b7d285076b0d3853b6ae4e993b6348777f9d3afe5e` |
