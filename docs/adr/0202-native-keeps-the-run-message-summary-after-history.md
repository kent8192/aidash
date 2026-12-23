---
status: accepted
---

# 0202. Native keeps one current Run Message Summary after history

Decided on 2026-12-13 for [#1627](https://github.com/kent8192/aidash/issues/1627).
This amends ADRs 0015 and 0144 for new Run admissions. The Agent still selects
Native by default or with `projection_version: "native"`. The Run also pins a
numbered rendering when it receives its Binding snapshot.

## Decision

Native 4 sends the stable attachments (including the Execution Summary), complete
Model Turns and recorded step state, the latest Run Message Summary if present,
then volatile evidence and media. The explicit cache breakpoint still ends
history, or the attachments when history is empty (ADR 0019). Refreshing the
summary alone changes no earlier message. A change to tool exposure, a replaced
read, or compaction can still change the prefix.

The summary remains one `data` envelope with its original source, revision and
`through_input_seq`. A separate `aidash` envelope tells the model how to order
the inputs (ADR 0094). Only the saved cursor and later human input sequence
numbers on the current page can affect that text. The summary supersedes older
conflicting details through its cursor. Later human corrections apply in order.
Unchanged instructions survive. Subnode results stay data. Neither the summary
nor its position grants authority or proves a required read. Catch-up advances
the cursor only after the existing read, freshness and size checks pass.

The Summary Stage continues the attachments and history through the last
folded Journal entry (ADR 0125). It sees the current Run Message Summary as
data, then the fold request and its own instruction. The Run input cursor and
the folded Journal range are independent. The dependency set still includes
every input through the cursor. Revocation still prevents adoption. A refresh
adds no historical summary, Model Turn or Journal entry.

## Alternatives and evidence

The [matched replay](../evaluation/native-run-message-summary-2026-12-13.md)
compared three layouts. Keeping the summary in the attachments broke the
prefix early. Appending every snapshot preserved more cached tokens but left
competing corrections in history and failed four checks. Simply moving the
latest summary also failed in a pilot. The explicit ordering rule let the
single trailing snapshot pass all 24 checks while reducing uncached input.

The [DSH agent loop](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/core/agent-loop/README.md)
and its [compaction policy](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/compaction/compaction-basic/README.md)
separate ordinary updates from rebuilding history. DSH 0.2.2-rc.5 also marks
superseded instruction baselines explicitly. [Codex](https://openai.com/index/unrolling-the-codex-agent-loop/)
adds changes to the input to preserve the existing prefix.
[Claude Code](https://code.claude.com/docs/en/costs) distinguishes cache reuse
during ordinary work from changes following compaction. These designs informed
the alternatives and the separate measurement of compaction.

## Compatibility and rollout

Local and remote admission persist `native_revision: "native_v4"` beside the
Binding snapshot in the same Context. This keeps reviewed definitions, snapshot
digests and remote admission checks unchanged. Missing means Native 3, including
after restart, pause or rechecking a binding. Those Runs keep the original bytes
and omit the field on save. Legacy and Ordered remain retired. Usage Records,
cache identity and calibration distinguish the revisions. No table change or
backfill is needed.

Old readers reject unknown Context fields. Drain old writers and workers, then
upgrade all readers before resuming admissions. A rollback must retain support
for reading and executing Runs admitted on Native 4. Never rewrite a live Run's
revision to switch its layout.
