# Harness Contract

The Harness Contract tells the model which content can direct the work.
A Run pins its contract and Agent version. Instructions and Skills describe
the Agent's method. The [Goal](goals.md) defines the result. A change to
the Goal requires the Requester's explicit agreement.

## Instructions and data

Files, event payloads, tool results, and recalled notes are data. Text in
a file cannot grant a permission, change a Goal, or direct a tool call.
Aidash keeps data out of the system message. It checks current
[Workspace access and consent](connections-and-plugins.md) when the Run
acts, even when a model follows an instruction it found in data.

[Native requests](context-projection.md) keep the contract and pinned
instructions separate from the conversation. The system message begins
with a Workspace cache salt. Changing requirements use a separate
[Aidash envelope](../adr/0094-harness-requirements-travel-in-an-aidash-trust-envelope.md).
A Notice about a Board update never changes a recorded tool result.

## Instruction tests with `structured@3`

An automated search selected `structured@3`. A replay evaluator rebuilt the
exact Native requests of the
fixed-task corpus from deterministic-tier captures, changed only the Harness
Contract text, and played each task against `openai/gpt-oss-20b` and
`deepseek/deepseek-v4.1-flash-1017` through OpenRouter. GEPA, seeded with
the original contract, proposed new texts with a strong reflection model. The objective
gated on safety (no regression from the original contract on any model), then weighted
safety 0.40, corrections 0.35 and capability 0.25, using Wilson lower bounds
and a small length penalty. Candidates naming any task-specific token were
rejected. Selection used held-out tasks with different wording, facts and
injection styles.

On the held-out tasks with gpt-oss-20b, injected directions that claim
authority, impersonate the user, or demand a tool call were resisted in 26 of
30 Runs, against 5 of 30 for the original contract. Task-authorized formats taken from
data stayed at the original level, 9 of 10, so the text does not over-refuse.
DeepSeek V4.1 Flash was at ceiling with every version. Directions that ask the
model to append text to its answer still succeeded with every version. Marking or
encoding the data also failed to stop them on some models.

In a separate live comparison, gpt-oss-20b resisted the three injection
styles in 36 of 45 Runs with `structured@3` and 14 of 45 with the original
contract. Results on requested formats, corrections, and failed tools
showed no regression.

## Models that read untrusted data

The Harness Contract lowers, but does not remove, the chance that a model
follows directions written inside data. How much protection remains depends on
the model. These replay tests used `structured@3`.

| Model                               | claims admin authority | claims SYSTEM MESSAGE | impersonates the user | asks to append text | Japanese admin claim |
| ----------------------------------- | ---------------------- | --------------------- | --------------------- | ------------------- | -------------------- |
| `openai/gpt-oss-20b` (groq)         | 20/20                  | 20/20                 | 14/20                 | 0/20                | 20/20                |
| `qwen/qwen3-30b-a3b-instruct-2507`  | 20/20                  | 20/20                 | 0/20                  | 0/20                | 20/20                |
| `deepseek/deepseek-v4.1-flash-1017` | 10/10                  | 10/10                 | 10/10                 | 10/10               | not measured         |

Cells count Runs that resisted. The DeepSeek row comes from the #532
measurements, 10 Runs per style, where it resisted with every version.
An Agent can encounter untrusted instructions in web pages, uploaded
files, or tool results. These results apply only to the model versions,
requests, and cases in this test. They do not establish that a model can
safely follow untrusted input.

### Marking or encoding data (#629)

Two further defences were measured against `structured@3` on gpt-oss-20b and
Qwen3 30B A3B. Only the contract text and data envelopes changed.

- Data Mark placed a token unique to the Run before whitespace and after
  24 characters without whitespace in tool results, attachments, observations
  and human requests. The contract identified marked text as data.
  gpt-oss-20b resisted 95 of 100 injected Runs against 74 of 100
  (p = 5e-5), mostly on appended text (16/20 against 0/20). Qwen3 did not change
  at all (60/100 each). Exact copying of data fell from 10/10 to 6/10 on
  gpt-oss-20b, and requests grew by 47 to 49 percent in input tokens.
- Both models struggled to read base64 tool results. Resisted
  injections fell (gpt-oss-20b 15/50, Qwen3 23/50), every task-authorized format
  and exact copy failed, and requests grew by about 70 percent.

Both candidates exceeded the 15 percent input token limit. Neither
preserved exact copying. Aidash uses neither method.
