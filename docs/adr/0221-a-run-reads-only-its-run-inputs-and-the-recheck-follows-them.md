# A Run reads only its Run Inputs, and the Read Recheck follows them

Decided on 2026-12-15 in #1733, which also covers #1729. This amends:

- [ADR 0116](0116-a-repeated-check-adds-no-audit-row-and-what-a-run-has-read-is-rechecked-on-its-own-schedule.md): what the Read Recheck accepts.
- [ADR 0110](deprecated/0110-agents-create-subnodes-which-are-run-scoped-groups-not-nodes.md): its amendment of 2026-11-06 on Subnode crossing.
- [ADR 0125](0125-compaction-offloads-to-the-context-journal-and-no-model-decides-what-is-kept.md): what a summary depends on.
- [ADR 0189](0189-check-conducted-read-dependencies-before-handoff.md): what a handoff carries.

## Context

On the OCR rig the Read Recheck failed in two opposite directions.

Some deliveries reached Runs they should not have reached:

- a Work Queue notice paused its receiver when the receiver's Thread differed from the Card (#1530);
- a fresh participant was refused `run.read` when its step was admitted (#1575);
- an ordinary participant update reached a sibling item (#1632, #1633).

Some rechecks did not reach far enough:

- a required message on the current Thread stranded the Conductor (#1539);
- a Subnode message paused its parent during summary compaction (#1609);
- nothing defined how far a participant's reads on a private Item Thread reach (#1626).

On the writer side, posts were missing their publisher rows (#1624, #1625, #1729).

From 17:42 to 23:59 JST on 2026-12-13 the backend logged 3,841 `task_visible` refusals and 18,642 "publication not delivered" refusals.

The cause was structural. More than ten places decided whether a Run may see a record. They combined policy, Thread membership, idempotency-key prefixes and publisher rows in different ways:

- Showing a Thread recorded every message in it as a read.
- A record whose producer was unknown passed.
- Only messages with certain key prefixes were checked for delivery at all.

## Decision

1. **Audience.** Every write of content names who it reaches. There are four Audiences:
   - `Run`: one Run.
   - `Item`: the Participants of one Work Queue Item.
   - `Subnode`: its creator and members.
   - `Thread`: its Participants.

   An Item's result leaves the Item only through a Work Queue Delivery, which is a new write outside the Item. When the Delivery is posted on a Card link Thread, its Audience is that `Thread`: the link's Participants are exactly the queue's declared downstream recipients (ADR 0212), so the write reaches the same Runs as one `Run(recipient)` write per recipient, and a recipient that joins the link later receives it through `admit`. Work Queue notices, wakes, a Run's own Task, a recalled memory fact and a Run admitted from another Node all use `Run`.

   A post that a Run on another Node writes into a Home Thread, with its attachments, also uses `Run`. It reaches the Run that created the Task when one did, and otherwise the Run admitted on the receiving Card. When neither exists, only people receive it, and Runs that join the Thread later do not. A replay of the post delivers nothing new. A peer admission's own Task is `Run(admission)` in the receiving Tenant, and its Home Thread has no local workspace event stream. The peer chooses that Task ID, so the admission is refused when the ID is already published in another Tenant or Thread.

2. **Run Input.** A Run Input records that one piece of content reached one Run. One domain function (`provenance::deliver`) turns a write into Run Inputs for the Runs in its Audience at that moment. A Run that joins later receives the earlier content of its Audiences from `provenance::admit`. The producer is never its own recipient. A Participant who leaves keeps its Run Inputs. Revocation works only through policy.
3. **What a Run may read.** A Run sees, and records as a read, only content it received as a Run Input or wrote itself. This applies to a Thread snapshot too.
4. **The Read Recheck follows Run Inputs.** The recheck is one domain walker with no IO (`provenance::Recheck`). For each read on the walk it checks two things:
   - a read that is neither a Run Input of the reading Run nor written by it is `NotDelivered`;
   - otherwise the reader's delegation chain must still pass policy for it.

   The walk then continues to the reads of the content's producers. It never consults Thread membership. Provenance survives Item and Subnode borders.
   - The one exception: a Task that a Subnode's creator hands to the Subnode reaches its members without a recheck of the creator's reads, as ADR 0110 says.
   - A summary is the Run's own output, and its provenance is the Run Inputs of its sources.

5. **Verdicts.**
   - `Allow`.
   - `NotDelivered`: a writer bug, and the rig warns on it.
   - `PolicyRevoked { check, subject }`.
   - `Unconfirmed`: a Node did not answer; ADR 0117 still holds.
   - `Removed`: a source is gone. It is reported only when nothing refuses (#1430).
6. **One writer, checked statically.** Content and its Run Inputs are written only through the Run Input writer, and Run paths decide visibility only through the walker. The CI `scope` job rejects three things:
   - raw `Message::append*` calls;
   - writes to `authorization_run_reads`, `authorization_run_outputs` or `run_inputs` elsewhere;
   - old visibility functions on Run paths.

   Person views keep their checks unchanged. A person sees a Run, Task or message only if policy allows it
   and they may also see what its producing Run read, as before. Run Inputs do not apply to people. The
   policy-only `person_visible_*` checks are for one read inside a walk, which follows the producers itself;
   they never decide a person view alone.

7. **Every kind.** Every kind of read needs a Run Input: message, task, run, memory, artifact, generation, conversation, workspace events, Drive file and attachment.
8. **No repair.** Rows written under the old rules are not repaired. Rig databases are recreated.

## Consequences

A model test (`crates/aidash-domain/tests/provenance_model.rs`, `proptest-state-machine`) runs the production functions against an expectation written from the Audience rules alone. Its bounds are three Runs (one may be remote), one Thread, one Item and one Subnode. It checks three properties:

- delivery matches the rules, and no Item content leaks out of the Item;
- P1: anything delivered and read passes the recheck unless something on its walk was revoked, unconfirmed or removed;
- P2: the recheck never accepts a read of content that was neither delivered nor produced.

It runs 2,000 cases in CI and 100,000 locally before merge. Mutation checks showed that the harness sees leaks, missing `NotDelivered` checks, wrong cuts, producers as their own recipients, swapped verdicts and a walk that stops early.

Delivery now costs one Run Input row per recipient. A Run that joins late is given the earlier content of its Audiences when it joins.

ADR 0189's handoff dependencies are the Run Inputs and reads of the Conductor Run. They are checked with the same walker under each recipient's authority.
