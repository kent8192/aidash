# Evaluation

The [Plugin benchmark](evaluation/plugin-benchmark.md) measures Task results and
cost of real models on the Workspace interfaces. The other tools here work
offline on exported data or on synthetic requests.

| Tool                                   | Use                                                                                                                                                   |
| -------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| `scripts/native_cache_evaluation.py`   | Freeze and score paired runs of the prompt cache. See the [runbook](evaluation/native-cache-runbook.md#freeze-a-paid-comparison-before-any-dispatch). |
| `scripts/ocr_transaction_trial.py`     | Decide the throughput and delivery of a book transcription trial from its export.                                                                     |
| `scripts/context_recovery_probes.py`   | Generate questions about a long history, as described below.                                                                                          |
| `scripts/optimize_context_recovery.py` | Improve the summary prompt and the marker against those questions.                                                                                    |
| `scripts/projection_summary_replay.py` | Compare message projections on synthetic requests.                                                                                                    |
| `scripts/prompt_cache_route_probe.py`  | Check how one provider route caches a growing conversation, without Aidash.                                                                           |

## Context recovery probes and offline prompt optimization

Generate probes from a JSON array of Context Journal `{seq, event}` records, or
flat fixture events. The generator reads explicit `KEY=value` constraints from
human responses and tool results, keeps the latest scalar value, accumulates
`EXCLUDE-` values, and extracts explicit identifiers, including tool inputs, and person response text.
Only tools named with `--side-effect-tool` produce outcome probes. Each probe
contains a journal sequence, type, question and exact string answer. This is a
conservative syntax-based extractor, not a semantic parser: inspect its probes
and supply representative transcripts before drawing conclusions.

```sh
python3 scripts/context_recovery_probes.py private/journal.json \
  --side-effect-tool record_note --output private/probes.json
```

The optimizer uses DSPy model clients and GEPA with two shared candidate strings:
one Summary prompt and one marker. Each panel model summarizes the same journal
and answers the generated probes from that summary and marker. Answers are
matched exactly; the score for each Run is the lowest panel score. GEPA receives
feedback naming missed probes. The marker must retain `{from_seq}` and
`{through_seq}`. Results and feedback may contain the source text: keep them in
`private/` and use synthetic data or Aidash evaluation Runs only.

Examples are a JSON array with unique `id`, `source` (`synthetic` or
`aidash-evaluation`), `split` (`train`, `validation`, or `test`), `journal`,
and optional `side_effect_tools`. Test examples also need a boolean
`task_completed` from an independent task oracle. GEPA sees only train and
validation; the output groups held-out probe scores by task completion so the
relationship can be checked before using the score as a proxy. Empty groups and
small samples do not establish correlation. The optimizer does not run Aidash or
verify the supplied completion labels. `--max-metric-calls` bounds GEPA metric
calls, not provider calls or spending: each episode calls every panel model
for a summary and answers, and reflection plus final validation and held-out
scoring add calls.

```sh
# Offline smoke test: fake models and no paid calls.
uv run --with 'dspy>=3.4,<4' --with 'gepa>=0.0.21' \
  python scripts/optimize_context_recovery.py --dry-run \
  --output private/context-recovery-dry-run.json

# An explicit optimization uses the configured provider credentials and may cost money.
uv run --with 'dspy>=3.4,<4' --with 'gepa>=0.0.21' \
  python scripts/optimize_context_recovery.py --examples private/recovery-examples.json \
  --model openrouter/example/family-one --model openrouter/example/family-two \
  --reflection-model openrouter/example/reflection --max-metric-calls 20 \
  --output private/context-recovery-result.json
```

## Retired evaluators

The fixed-task evaluator, the matched projection comparison and the capability
exposure comparison were retired on 2026-12-31. They created Runs through the
Node, subject token and Agent version APIs that
[ADR 0284](adr/0284-start-with-independent-workspaces-and-a-new-database.md)
removed. Their reports stay in [`docs/evaluation/`](evaluation) as records of the
earlier versions, and the [comparison protocol](decisions/projection-comparison-protocol.md)
stays as a decision. Read the tools and their guides at
[the last commit that had them](https://github.com/kent8192/aidash/blob/b56b3d5fc7184c443532280edde9049210daf8f8/docs/evaluation.md).
