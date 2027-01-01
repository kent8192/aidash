---
status: accepted
---

# Discover work within a Duty and share experience through Memory

A collections team can learn that a customer requires a purchase order
number on invoices. Whether an invoice is still unpaid requires a fresh
check. Copying a Workspace summary into every Run would repeat stale
information and consume context once per Participant.

Keep [Shared Task Context](0291-unified-agents-and-shared-context-over-acp.md)
scoped to one Task. Participants check current facts at their authorized
sources and retrieve lessons through Memory Summaries and Memory Lookup.
Dreaming may identify patterns across Tasks and propose improvements
to Skills, Agents or Duties. Preserve each source's independent withdrawal and human edits.
A suggestion grants no authority and changes no active Duty or Skill.

The Requester selects the initial Agents and any additional Agents for
[the Duty](0290-duties-deliver-events-to-ordinary-tasks.md). Each Participant
can discover work within the reviewed Goal. Starting first confers no
authority to assign work. Keep schedules in Duties. Use the standard
[Agent Skills](https://agentskills.io/specification) description for when
a Skill applies and its Markdown body for recommended steps and outcomes.
Peers choose the order of work as evidence changes.

## Decisions from the first review

- **Starting work (Q1, Q3).** The Requester specifies a positive starting
  count for each initial Agent. Their sum determines the initial number
  of Participants. Pin versions by default. Allow automatic updates by
  choice, with renewed review before expanding Connection access or the
  scope of external actions.
- **Capabilities (Q2, Q7).** Each Agent retains its own capabilities.
  A Task-local Agent can use at most its creator's capabilities. Listing
  a helper or admitting one does not lend its tools to another Participant.
  Participants can find and read permitted Tenant Registry Skills available
  to the Workspace. Reading instructions grants no access.
- **Discovery (Q4, Q5).** An ordinary Duty can pair a Goal with a built-in
  Skill for discovering work. Handle findings within that Goal in the same
  Task. For a separate Goal, prefer an event to an existing Duty within
  the preauthorized scope. Otherwise propose a Task or Duty in the human Inbox.
  These Tasks are independent peers.
- **Overlap (Q6).** Use a Workspace case key to check for related work.
  Two teams can investigate the same invoice. Sharing a case key neither
  reserves the investigation nor proves two intended actions are identical.
- **Learning (Q8, Q9).** Distinguish facts, inferences and recommendations
  in Workspace Memory. Keep the sources behind cross-Task conclusions
  identifiable and independently withdrawable. A proposed change to a
  Skill, Agent or Duty includes supporting observations, a diff and the expected
  benefit. A person decides whether to adopt it.

## Decisions from the second review

- **Recall and synthesis (Q10–Q12).** Limit recall to material relevant
  to the Goal. Keep individual notes as the sources for any summary.
  Extract experience after each Task. Use both change volume and elapsed
  time to decide when Dreaming revisits changed material for patterns and
  improvement proposals. The timing of a reader's summary is a separate
  decision.
- **Conflicting observations (Q13).** Preserve both observations and
  identify the disagreement. A more recent payment term may concern a
  different contract. Check the applicable contract before acting.
- **Participation (Q14–Q15).** If an initial Agent is unavailable, wait
  and notify the Requester before starting the Task. When a review round
  follows the retirement of all Participants, use the initial roster
  again. Additional Agents join through help requests.
- **Updates (Q16).** Automatic updates require renewed review when
  effective permissions expand, disclosure reaches new destinations or
  spending terms expand the Requester's exposure.
- **Cases (Q17).** Prefer an issuer-qualified external identifier or a
  Duty's key rule. An Agent may propose a key if neither exists.
- **External actions (Q18).** Check for the same intended action across
  the Workspace before dispatch. Consider the case, purpose, target and
  operation. Preserve distinct requests for legitimate repeats. A second
  investigation does not justify a second reminder.
- **Portability (Q19).** Apply the same Agent Skills specification to
  standalone and Plugin Skills. Keep Aidash scheduling and permissions
  in Duty and Agent configuration.

## Decisions from the third review

- **Just-in-time recall (Q20, Q23).** Generate a temporary Memory Summary
  from readable notes without saving the result. Use the Goal, the current
  work, Duty input and the Agent's specialties and Skills to assess relevance.
  A specialty can improve rank without excluding other subjects. Keep
  conflicting evidence visible. Check access, revisions and withdrawal
  again before delivery. Discard the result if any input has become invalid.
- **Cases (Q26–Q28).** Any Task can carry zero or more case keys. Associate
  individual Work Claims and External Operations with the relevant cases.
  For a permitted match, show the Task ID, a short Goal description, status
  and relevant handling information. Keep the other Task's Shared Task
  Context private to its participants.

## Preserve prompt caching

Follow [ADR 0203](0203-native-prompt-cache-goals.md). A change in recall
alone must leave the model-visible stable prefix byte-for-byte identical.
For native requests put temporary results after the cache boundary. Never
rewrite earlier history, tool definitions, the Goal or routing keys to
refresh a summary. Keep memory out of replayed history. For external
harnesses keep the shared instructions stable and deliver ephemeral results
through the coordination surface. Measure only what the harness exposes.

Compare otherwise identical requests with no match, a match, an edit and
a withdrawal. Verify the prefix and the absence of withdrawn content
separately. Compare eligible cache reads, input cost, latency and recall
quality against runs without automatic recall. An unreported cache read
is unknown.

## Recall for Participants (Q21–Q25, Q29–Q31)

This decision amends the explicit-lookup-only rule and Memory check 2 of
[ADR 0285](0285-sharing-and-spending-follow-the-workspace.md#memory).
Keep its Workspace boundary, independent withdrawal and equal standing
for all suggestions.

- Check relevance when a Participant starts and when its Goal changes.
  Supply a matching summary only on the first inference for that occasion.
  Recovery must recheck pending material and never replay a saved summary.
  Skip automatic recall for Goal judges and Dreaming. Explicit lookup
  remains available during work.
- Search the source language and English together across original text,
  descriptions, keywords, tags and trigger phrases. People can correct
  terms and add them to manual notes.
- Combine BM25, tags, entity matches and trigger phrases. Construct the
  summary deterministically from short descriptions and excerpts. No
  additional inference or embedding service is required for recall.
- Apply a relevance threshold, a count limit and a hard ceiling of 2,500
  tokens per summary, reduced to fit the remaining context and reply room.
  Omit weak matches, collapse duplicates and preserve material disagreements.
  Return nothing when no note qualifies.
- Compare the same Goal with and without relevant notes, after a Goal
  change, during ordinary continuation and after recovery. Check both
  engines for correct timing, access checks and no extra inference.
  Verify that a suggestion never becomes an instruction.

## Mixed-language recall (Q30, Q32–Q33, Q37, Q39–Q40)

A Participant can search for `A社 invoice PO番号` directly. The same
retrieval path serves the first inference and explicit lookup. Neither
translation at query time nor a model-generated English query is required.

- During extraction use original proper names and English business terms
  for generated tags, for example `["山田商事", "invoice", "purchase order"]`.
  Use English for generated keywords and triggers while preserving names.
  Adding a language requires no new set of translations on existing notes.
  Match original wording in the note itself. Keep stable entity IDs and
  known aliases where available. Never infer an official translated name.
- Use a Workspace synonym dictionary for recurring local terminology.
  Dreaming can extract equivalents and people can correct them. Apply
  equivalents at query time within the same Workspace.
- Keep exact identifiers separate from normalized search text. Split mixed
  text into searchable terms. Rank English words and Japanese text with
  BM25. Try character bigrams for Japanese and keep short entity names
  intact. Use known bilingual equivalents to connect terms such as
  `invoice` and `請求書`. A translation pair counts once for relevance.
  An explicit tag filter still restricts results.
- Preserve the original wording alongside a generated description.
  For an English description of Japanese evidence, show a short verbatim
  excerpt in parentheses, for example “Include the PO number on invoices
  for A社 (A社への請求書には発注番号を記載する)”. Keep both parts within the
  summary budget. Omit duplicate English text. Prefer the original alone
  to a misleading truncation.
  Do not invent a quotation if the original is unavailable.
- Check that English, Japanese and mixed queries find the same note when
  matching terms are present. Include a different customer with similar
  wording, a note without translations, and a withdrawn source. Measure
  ranking and prompt size separately. Unknown translations may miss.

## Note lifecycle (Q34–Q36, Q38)

- Make manual notes searchable by original text and supplied tags on save.
  When Dreaming is enabled, enrich them asynchronously. A missing model
  or failed enrichment must leave that initial search available.
- With Dreaming off, keep model-free retrieval available and skip model
  enrichment. On edit, replace indexed source text and invalidate derived
  terms immediately. Preserve human corrections separately. Reject late
  results for older revisions, deleted notes or withdrawn sources.
- Consider age and business validity when ranking and suggesting cleanup.
  An annual procedure can remain useful for years. Age alone never deletes
  a note. Honor explicit deletion, withdrawal and applicable retention rules.

## Learning across Tasks (Q41–Q43, Q47)

Dreaming may register a Workspace synonym automatically. A person can
correct it, remove it or prohibit its automatic return. Withdraw a learned
mapping when it loses its support. An independently authored mapping can
stand on its own. Synonyms affect retrieval only.

Amend the single-source restriction in ADR 0285 for inference notes.
Keep independently withdrawable observations separate. Save a conclusion
as a distinct inference note with references to its supporting sources.
If any support is withdrawn, hide the inference immediately and reassess
it from remaining evidence before reuse. The per-Run Memory Summary
remains ephemeral.

When several Tasks repeatedly create a similar Task-local Agent, Dreaming
can propose a reusable Agent definition with its rationale and supporting
observations. Only a person can adopt it in the Registry.

## Acting on observations (Q44–Q46, Q48)

A Requester can schedule an investigation even when no change has been
reported, or use a Watcher and filter to avoid unnecessary model calls.
A filtered event starts no new Task. If Participants investigate and find
nothing requiring action, they submit what they checked and what they
found. The ordinary Goal judge evaluates that result.

Publish observations to subscribed Duties. Each recipient applies its
own trigger, filter, Requester and permissions. Preserve the event chain,
suppress repeated activation for the same cause and case without new
information, and cap chain depth. Keep suppression separate from ordinary
delivery retries and independent scheduled checks.

## Examples to verify

- Remove the last source for a learned synonym. A manual equivalent
  remains available. A rejected mapping cannot return through Dreaming.
- Withdraw one of three inputs after an inference is saved. Neither lookup
  nor a pending summary may disclose the old inference. The two unrelated
  source notes remain available.
- Route an invoice observation from Sales to Accounting and back. A
  repeated observation cannot loop. A new payment receipt can justify a
  new check within the chain limit.
- Compare a filtered event with an investigation that found no discrepancy.
  Only the latter produces a candidate for independent judgment.

## Cross-Task action identity (Q49–Q50)

Extend [ADR 0286](0286-work-claims-have-bounded-ownership.md) across
Tasks in one Workspace. Compare the case when available, the intended
purpose, the Connection, operation and target. Check purpose against
the initiating request or event. A new Task ID or a different description
by an Agent cannot justify a second dispatch. A separately requested
reminder next week can. Preserve exact-call consent and recovery of
uncertain outcomes.

Without a case key, keep Task-level protection and compare intended
actions across Tasks where a stable external target permits it. Do not
claim cross-Task deduplication when the intent cannot be identified.

## Event chain bounds (Q51)

Default to eight hops. A Workspace can set its limit up to the system
ceiling of 32. Record the event that would exceed the limit, notify the
Requester and stop further activation along that chain.

## Inference lineage (Q52)

An inference may build on another inference. Trace each conclusion to
its original observations, count a shared observation once and reject
cycles. Withdrawing a source invalidates dependent conclusions even
through intermediate inferences.

## Proposals in the Inbox (Q53, Q55–Q57)

Show pending proposals in the existing human Inbox. Derive each item
from the pending decision at the target's scope. A Skill or reusable
Agent belongs to the Tenant Registry. Duty and Task proposals belong to
their Workspace.
A person must have current authority to change the target. Reading an
Inbox item does not grant access to the originating Workspace or its
Memory. Resolve the underlying decision once and remove it from every
affected Inbox. Keep the Run Inbox for Notices to Runs.

### Proposed Tasks (Q58–Q63)

A Participant can propose an independent Task when it finds work outside
the current Goal and no authorized Duty handles it. Dreaming can also
propose work based on a pattern across Tasks. A proposal starts no Run
and consumes no Slot. It remains pending after its originating Task ends,
subject to current access and source withdrawal.

For a Participant, the originating Task is the one it is working on.
For Dreaming, it is the Task whose completion triggered the discovery.
Other Tasks supply evidence only. Their Requesters receive no copy.
When periodic synthesis has no single triggering Task, retain the
inference note without creating a Task proposal. Never pick a recipient
from the evidence alone.

Only the originating Task's Requester can see the item or decide it.
An administrator role alone grants neither right. Check this rule on
listing, opening and deciding the item. Never transfer it to an
administrator when the Requester loses access.

The Requester may edit the title, Goal, initial Agents, participant count,
execution limits, input files and case keys before accepting. Keep the
proposal and the accepted values distinguishable. Apply ordinary Task
creation checks to the final choices under the accepting person's current
authority. That person becomes the new Task's Requester. The new Task
is independent of the originating Task.

### Registry changes

Before sharing a proposal from a Restricted Workspace, a Workspace Member
reviews the exact diff and rationale intended for the Tenant. Only approved
material reaches the Tenant Inbox. Keep original notes, Tasks and private
evidence in the Workspace. A Tenant Owner or Administrator decides whether
to adopt the Registry change. One person with both roles can perform both
reviews. Authority to publish a Registry change alone never authorizes
disclosure from a Restricted Workspace.

Group equivalent Registry proposals only after their respective disclosures
are authorized. Expose only approved material. If the target version changes,
reassess against the latest version. Retire a proposal already satisfied.
Otherwise present a revised proposal for review and renew sharing approval
for changed private material. Never apply the stale diff.

### Checks

- Compare three invoices from Tasks with different Requesters. When the
  third Task triggers Dreaming, only its Requester receives the proposal.
  The same pattern found during an independent periodic review produces
  an inference note and no Inbox item.
- Have a Participant propose work and finish its Task. Confirm that only
  its Requester sees the pending item. A different Tenant Administrator
  in the same Workspace cannot open or accept it. Accept an edited Goal
  and check that the new Task uses the edits and the original is unchanged.
- Propose a Task, a Duty change and a Skill change. Resolve one and check
  that the others remain available to their appropriate reviewers.
- Withhold approval in one of two Restricted Workspaces suggesting the
  same change. The Tenant sees only the approved proposal, with no hint
  that a second Workspace contributed. After both approve, show one item.
- Update the target while a proposal is awaiting review. A stale acceptance
  cannot change the new version.

## Initial release (Q54)

The prior Duty selection behavior has not shipped. Require the new
roster on creation. No migration or compatibility mode for a deployed
roster is needed.
