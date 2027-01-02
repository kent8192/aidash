---
status: deprecated
---

# Typed media sources for Work Queue evidence

Amended by [ADR 0274](../0274-retire-mandatory-evidence-gates-and-add-bounded-delivery-follow-ups.md). `MediaSourceRef` still identifies media inputs after Evidence Requirements end.

Decided on 2026-12-20 for [#2014](https://github.com/kent8192/aidash/issues/2014)
and [#2010](https://github.com/kent8192/aidash/issues/2010). This amends
[ADR 0211](0211-evidence-for-a-work-queue-item.md).

## Page identity

Two Nodes can serve different documents at the same path. A filename can
also occur in several messages or Agent versions. A displayed name alone
cannot prove which page reached a reader.

A `MediaSourceRef` identifies the requested Drive Node and path, Reference
path, Reference Document path or Thread Attachment filename. Match the
variant and all its fields. Normalize surrounding slashes on paths and
validate Node names before admission. A plain path never selects a Drive.

A successful image read records a `PageImageOrigin` with the corresponding
Drive entry, Agent version or attachment handle. A Reference uses the Run's
file authority. The host rechecks authority before use. Compare complete
`PageImageSelection` values across readers, including the origin, source
digest, page, worksheet and cell range, and rendered image digest.

## Admission and isolation

Queue inputs retain ordinary strings for shorthand, Scratch Space and other
non-media work. A Playbook uses `$input` for page checks. Bind it to the
item's sole structured media input before deduplication and the limit of 64
distinct checks. Refuse missing, textual or multiple inputs for that binding.

An isolated reader can address a Drive by Node and path. Refuse independent
reading of a Reference, Reference Document or attachment at admission while
the plan cannot supply a unique authorized file or attachment ID. Ordinary
page evidence can use all four origins.

Each private submission returns one state. `more_pages` keeps the reader
isolated and active. `waiting_for_peers` keeps it isolated and supplies the
wait in seconds. Only `all_released` delivers deferred work, after every
required reader in the current attempt has committed every assigned page.

Record each Pass destination with its own Thread and direction. A forwarded
Ask answer must carry the original request ID.

## Upgrade

Deploy dual readers before enabling typed writers and the new tool pins.
Retain historical declarations for pinned Runs. Decode old image records
using their authority handles. Preserve unresolved legacy assignments in
isolation. Resolve old unqualified requirements only from the item's
authorized records. If the origin is missing or ambiguous, hold judgment
without spending a correction round. Keep completed outcomes intact.
