# Run Message Summary refresh on Native

[ADR 0202](../adr/0202-native-keeps-the-run-message-summary-after-history.md)
selects one current summary after history with explicit input ordering for
new Runs. A [prompt-free record](native-run-message-summary-2026-12-13.jsonl)
contains all 72 starts in the final comparison.

## Decision rule and observations

Rank by the sum of cache reads divided by the sum of input tokens immediately
after a summary update with no compaction. Require an improvement over Native 3,
no increase in total uncached tokens, and a median completion time no more than
110% of the control. A single wrong correction, lost instruction or missing
required read disqualifies a candidate. The control sets the comparison even
when it makes mistakes.

| Layout                          | Update reads / input | Hit rate | All reads / input | Uncached | Median seconds | Wrong / 24 |
| ------------------------------- | -------------------: | -------: | ----------------: | -------: | -------------: | ---------: |
| Head (Native 3)                 |       3,256 / 84,782 |    3.84% |  11,008 / 138,863 |  127,855 |          4.012 |          8 |
| Latest after history (Native 4) |      52,616 / 86,282 |   60.98% |  72,830 / 141,263 |   68,433 |          3.747 |          0 |
| Append every update             |      61,052 / 87,033 |   70.15% |  75,444 / 141,561 |   66,117 |          3.818 |          4 |

Native 4 used 46.5% fewer uncached tokens and 1.7% more total input. The
median common prefix on updates grew from 840 to 19,488 serialized message
bytes. Byte counts are diagnostic. Only provider counters enter the hit rate.

| Event and start-to-start gap | Pairs per layout | Head reads / input | Latest reads / input | Append reads / input |
| ---------------------------- | ---------------: | -----------------: | -------------------: | -------------------: |
| Update only, under 2 s       |               12 |     2,606 / 70,933 |      39,806 / 72,133 |      52,220 / 72,735 |
| Update only, at least 2 s    |                3 |       650 / 13,849 |      12,810 / 14,149 |       8,832 / 14,298 |
| Compaction only, under 2 s   |                3 |       776 / 13,345 |         402 / 13,645 |       1,206 / 13,644 |
| Neither, under 2 s           |                3 |     6,976 / 20,890 |      19,812 / 21,190 |      13,186 / 21,039 |

Three initial starts per layout count only in the overall totals. No other
event and gap combinations occurred. Compaction-only reuse fell from 5.81%
to 2.95% in this small sample. Every final start matched a response and both
token counters were present. Missing counters remain unknown and an incomplete
comparison cannot select a winner. Earlier setup attempts failed before a
completion (one direct HTTP 402 and an unavailable route with HTTP 404, also
confirmed by a separate diagnostic). They supplied no paired measurements.

## Method and limits

Each of three repetitions rotated the layout order. A fresh random system
prefix isolated each eight-request block. OpenRouter routed
`deepseek/deepseek-v4.1-flash-1017` to Fireworks (`fireworks/ultrafast`,
ZDR, no fallback, reasoning disabled, temperature zero). Model, system
instructions apart from the salt, tools, supplied reads, corrections and
compaction schedule were fixed. The append simulation inserts every cumulative
snapshot in history and the common instructions give priority to the highest
cursor. The latest-only candidate adds the separate Harness ordering rule.
In earlier pilots without that rule, head/latest/append missed 9/14/7 checks
with reasoning off and 4/9/4 with medium reasoning. The final replay used
the same synthetic task, so it provides no independent generalization estimate.

Two long archived reads precede eight successive inputs. The third corrects
the destination before the next summary. The fifth replaces the first archived
result with an elision marker in all layouts. This simulates a fixed compaction
boundary. Each answer must preserve parcel class and units, apply corrections
and supply a code available only from the latest record. The model receives
the reads. Separate Executor tests exercise the mandatory-read gate, rejection
of superseded attempts, summary acceptance, restart and source revocation.
The provider replay has no Run-level acceptance or discard event.

Time is the median of three sums of eight client request durations. It excludes
the scheduled 2.1 s pause before the sixth start. This measures completion of
the replay on one route. Production Run latency, the original OCR workload
and other providers remain unmeasured. No active Run was edited or replayed.

## Reproduce

The offline tests recompute the decision from the saved observations. Generate
the synthetic inputs and check the layout without credentials or network calls
after building the example.

```sh
python3 -m unittest discover -s scripts -p test_projection_summary_replay.py
mkdir -p private
cargo run --locked -q -p aidash-domain --example summary_replay > private/summary-inputs.jsonl
python3 scripts/projection_summary_replay.py private/summary-inputs.jsonl private/summary-dry.jsonl
```

An optional paid run uses a fresh output path, `OPENROUTER_API_KEY` in the
environment and `--execute`. It accepts only the reviewed synthetic fixture
and sends at most 72 requests. The 24 distinct inputs matched the measured
fixture after canonical JSON encoding (SHA-256
`6ed8591f70ea68f24d30aa78558160723987852c9816c2bde84d9f8c43fd553d`).
