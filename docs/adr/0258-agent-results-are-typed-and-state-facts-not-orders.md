---
status: accepted
---

# 0258. Agent results are typed, state facts and leave the next action to the Agent

Decided on 2026-12-22 in the [#2199](https://github.com/kent8192/aidash/issues/2199) grilling; the shape of the result was fixed on 2026-12-23. It covers [#2188](https://github.com/kent8192/aidash/issues/2188), [#2189](https://github.com/kent8192/aidash/issues/2189) and [#2190](https://github.com/kent8192/aidash/issues/2190). It amends [ADR 0120](0120-a-refusal-after-the-gate-pauses-only-when-a-person-on-the-runs-node-can-lift-it.md), [ADR 0129](0129-a-run-waits-out-a-service-that-does-not-answer-and-goes-on-by-itself.md), [ADR 0183](0183-park-environment-failures.md), [ADR 0106](0106-tool-calls-are-failed-or-uncertain-and-an-idempotent-declaration-makes-a-call-replay-safe.md), [ADR 0186](0186-correct-harmless-tool-input.md) and [ADR 0253](0253-task-settlement-typed-failures-and-deliverable-lineage.md).

## Context

Refusals and failures reached the Agent as free strings, Rust debug output, bare codes or successful JSON that held an error, and each reader interpreted them on its own. In a live benchmark, a patch whose receipt was missing was looked up 103 times in 41 minutes, although looking it up could never create it (#2188). A bare "forbidden" and bare variant names left Agents unable to tell what had happened, and Tasks ended in `could_not` (#2190).

## Decisions

### One typed result

Every result, error and notice that reaches an Agent takes one typed form, and one without explanatory text does not compile. This covers built-in tools, Tenant HTTP and MCP tools, external Agents and notices.

The result has a `status`. Content that is specific to a tool goes in `data`.

| Status      | Meaning                                      |
| ----------- | -------------------------------------------- |
| `done`      | The call succeeded.                          |
| `waiting`   | The call is waiting.                         |
| `rejected`  | Nothing ran.                                 |
| `failed`    | It ran or was attempted and did not succeed. |
| `uncertain` | Aidash does not know whether it took effect. |

`rejected`, `failed` and `uncertain` must carry:

- `code`
- `message`
- `may_have_run`, always false for `rejected` and always true for `uncertain`
- `same_call`, whether the same call `fails_again`, `may_succeed` or is `unknown`

`available` is optional and lists only means that this Run can use.

A refusal that arrives after part of the call may have happened is never `rejected`. It is `failed` when Aidash knows that the call did not succeed, and `uncertain` otherwise. A Declined Call is `rejected`, because a person declined it before it ran, and the same call fails again.

A result that waited 5 minutes or more also carries `waited_seconds`.

The five statuses are explained to the model once, in the shared instructions. The shape of each tool's return is not sent to the model.

The Run still decides what to do next from `ToolContinuation` ([ADR 0240](deprecated/0240-conductor-requests-typed-continuations-and-wait-permits.md)). This result is what the model reads. It is not a second continuation.

### Facts, not orders

The text is English and states facts and available means. It gives no orders, because the next action is the Agent's to decide. Aidash never decides it.

Aidash's own words and quoted words are separate fields. A quote names its author. Text from outside, including an outside tool's error, is quoted and never rewritten.

### Who checks an unknown outcome

Each tool declares who checks an outcome Aidash does not know: the Agent for what it can inspect itself, such as scratch files, and a person for outside sends and payments. The order is:

1. Aidash's own records.
2. The Agent, when the tool names the Agent as its checker and the Run has the tool that reads what is in question.
3. A person.

Tool names become a type. A tool does not compile until it declares its replay safety and its outcome checker. Tenant HTTP and MCP tools default to unsafe.

A patch with no receipt is handled by what Aidash knows about the Scratch Space volume:

- On the same volume as the pending claim, apply the patch again with the same claim. The helper's lock and receipt make a late first request harmless.
- When the volume changed, the Agent is told that it changed after the patch was sent, and that the current file content is what the volume holds now.
- A receipt with no result, left by a helper that stopped midway, means the patch may be partly applied. The Agent is told so without a wait.

### Wait, return or ask a person

These classes are for the Runner's answers. Waits for other services keep ADR 0129, and a refusal that a person on the Run's Node can lift stays an Authority Pause (ADR 0120).

| Answer                                                                 | What happens                                                                                |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| A definite answer, such as one the Agent can act on                    | It returns to the Agent without a wait.                                                     |
| No answer, or a condition that ends by itself                          | Aidash waits up to 24 hours.                                                                |
| A condition a person must fix, such as a missing image or a crash loop | Retries after 2, 4, 8, 16 and 32 seconds, then a person is told that an operator is needed. |
| A code Aidash does not know                                            | The same as a condition a person must fix.                                                  |

Every code is placed in a class explicitly; there is no catch-all. Retry counts already recorded survive a worker restart. One place owns the mapping between Runner codes and HTTP statuses.

### Refusals of authority

For a resource the Agent can see, the result gives the reason and the kind of permission needed. For one it cannot see, the result reads the same as "does not exist". The HTTP API and other Nodes keep plain `forbidden`.

Uses of `Forbidden` that are not about authority move to the right kind of error. A 403 or 404 that hides whether something exists stays.

Every refusal carries a reason. Once every refusal does, the form without one is removed, so a refusal without a reason does not compile.

### Repeat guard

Every `rejected` result counts, by its `code`, for a call with the same tool and arguments. The second states that a third identical refusal pauses the Run, and the third pauses it. Failures of outside services and waits do not count. A Declined Call counts like any other `rejected` result.

### No reader for old results

Stored results in the old form are not read. Development and trial databases are recreated. A rig with a live OCR trial is never switched.

## Considered Options

- **Name the next action in a `next` field.** Proposed in the grilling and rejected by the owner: the next action is the Agent's to decide.
- **Free error text with a success or error flag.** Codex and Claude Code were compared. Codex has typed variants with free text and a success flag. Claude Code's local transcripts hold an error flag with free text that mixes facts with directives. Aidash instead requires the fields above and keeps orders out.
- **Keep waiting up to 24 hours on a code Aidash does not know.** Rejected. The 24-hour wait is only for no answer, or an answer with a known end condition. #2188 showed a 24-hour wait that could never succeed.
- **Report a changed Scratch Space volume as an unknown outcome.** Rejected: Aidash can say what changed.
- **Give the reason for every refusal.** Rejected for resources the Agent cannot see, because a refusal must not reveal that they exist.
- **Build a second continuation for the model's result.** Rejected: `ToolContinuation` already decides what the Run does.
- **Read old stored results too.** Rejected: the databases that hold them are recreated.

## Consequences

- Some HTTP statuses change, where `Forbidden` was used for something other than authority.
- Old stored results cannot be read, so this is a breaking change.
- A model now reads why a visible resource was refused. The refusal reasons added in #2092 were previously kept from models ([ADR 0253](0253-task-settlement-typed-failures-and-deliverable-lineage.md)), which this ADR amends.
- Types, Clippy and a static check reject a refusal hidden in a successful result, a catch-all arm in the code that explains errors, and new uses of the old form. The count of old-form uses may only go down.
