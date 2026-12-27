# Capability exposure evaluation

`scripts/evaluate-capability-exposure.py` compares the legacy and `deferred@1`
[Exposure policies](operations/registry-capabilities.md#deferred-capability-exposure)
on the frozen synthetic cases in
`tests/fixtures/capability_exposure_evaluation.toml`. The historical evaluation
design is retained in an injected-call driver for acceptance tests. For each
case the driver registers
the same tools and Skills under two new Agents, one without `exposure` and one
with `{"version": "deferred@1"}` (plus any budgets or Eager bindings the case
declares). The mock tests simulate one Task with each Agent and the Run
inspection; they do not execute a real Task.

Results are measurements only. The runner makes no accuracy, quality or cost
claim; a single Run per variant is not a statistical comparison. The report's
`accuracy_claim_approved`, `cost_claim_approved` and
`production_quality_approved` flags are always `false`.

## Current status: deterministic/mock acceptance only

The live CLI deliberately refuses before any HTTP request, Registry write,
Task admission or provider call. It retains its historical arguments so callers
receive an explicit error and an exclusive mode-0600 JSON error report instead
of accidentally starting a live evaluation. Neither supplying a bearer token
nor selecting `--approve-external-calls` enables live execution.

The retired Agent `max_steps` field no longer provides a Run step cap
(ADR 0141, #1022), and the retired Entry `skills` metadata is represented by
`tags` in the current Registry contract. The fixed-task live command has a
separate fail-closed guard, documented in
[the native cache runbook](evaluation/native-cache-runbook.md).

[#122](https://github.com/kent8192/aidash/issues/122) requires an opt-in real
hard spend ceiling before live-model evaluation. Aidash's recorded-spend
Budget can overshoot when a call is already in flight, and unpriced calls
cannot reach the limit; a polling timeout or a denied synthetic tool call is
not a hard model-spend ceiling either. Re-enabling live execution therefore
requires a verified provider-side or equivalent independently enforced
ceiling, isolated authorized credentials and Tenant, matched limits across
both variants, and confirmed cancellation. No such mechanism is asserted by
this candidate.

Run the injected-call acceptance tests without network or provider credentials:

```sh
python3 -m unittest discover -s scripts -p test_capability_exposure.py
```

These tests exercise the registration payloads and report behavior with a mock
API only; they do not verify actual Registry registration, a provider request,
an exposure comparison, or a Task's completion on a running server.
The historical comparison must also be updated or retired under
[ADR 0250](adr/0250-retire-legacy-exposure-policy-in-favor-of-deferred-v1.md)
and [#2137](https://github.com/kent8192/aidash/issues/2137) when the legacy
Exposure policy is retired. Neither cutover nor live cost parity is claimed.

## Historical API call inventory

These describe the original live driver and are not an enabled or independently verified live path.

| Purpose                     | Call                                                                                         | Defined at                                                       |
| --------------------------- | -------------------------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| Node identity               | `GET /.well-known/aidash`                                                                    | `server/src/apps/federation/peer/views/management.rs:43`         |
| Register tool, Skill, Agent | `POST /api/registry`                                                                         | `server/src/apps/registry/views/management.rs:40`                |
| Thread                      | `POST /api/threads`                                                                          | `server/src/apps/workspaces/views/management.rs:32`              |
| Task                        | `POST /api/threads/{id}/tasks`                                                               | `server/src/apps/workspaces/views/management.rs:60`              |
| Admit the Run               | `POST /api/tasks/{id}/delegate` with this node's ID                                          | `server/src/apps/federation/remote/views/management.rs:15`       |
| Find the Run and approvals  | `GET /api/state` (`runs`, `human_requests`)                                                  | `server/src/apps/execution/views/management.rs:20`               |
| Find Tool call approvals    | `GET /api/capabilities/approvals?state=pending&role=approver`                                | `server/src/apps/execution/capabilities/views/management.rs:364` |
| Answer approvals            | `POST /api/human-requests/{id}/answer`                                                       | `server/src/apps/execution/views/management.rs:80`               |
| Decide Tool call approvals  | `POST /api/capabilities/approvals/{id}/decide` with `allow_once` or `deny`                   | `server/src/apps/execution/capabilities/views/management.rs:377` |
| Run inspection              | `GET /api/executions/{id}`                                                                   | `server/src/apps/execution/views/management.rs:49`               |
| Cancel on timeout           | `POST /api/executions/{id}/control` with `{"action": "cancel"}`                              | `server/src/apps/execution/views/management.rs:59`               |
| Per-request usage           | `GET /api/threads/{id}` (`model.completed` events with `run_id`, `step` and `context_usage`) | `server/src/apps/workspaces/views/management.rs:41`              |

## Fixture

`version` and `instructions` describe the fixture. Historical `max_steps` values
remain in the frozen fixture for comparison provenance; they are not sent to
the Registry or enforced as a Run cap. `[[tools]]`
declares an `alias`, a `description` and a JSON Schema string; `[[skills]]`
declares an `id`, `name`, `description`, `instructions` and optional `files`.
Each `[[cases]]` entry has an `id`, `language`, `task` and `expected_tool`, and
selects `tools` (a list of aliases or `"all"`) and optional `skills`. It may
also set `remove_default`, historical `max_steps`, `eager` (aliases bound with
`"exposure": "eager"` in the deferred variant only) and a `[cases.deferred]`
table of budgets merged into the deferred policy.

## Report fields

The top level records `fixture`, `fixture_sha256`, the declared `profile`
(server revision, node, model, `model_acceptance: "unapproved"`),
`grade: "measurement-only"`, `external_calls` (`denied` or `approved`), the
approval flags above and `limitations`. `requests[]` lists every API call with
its phase, path, HTTP status and `round_trip_ms`. On failure, the report keeps
everything measured so far and adds `error`. The disabled CLI writes only
that error, because no request or measurement was performed.

Each `cases[]` item has the case inputs, `tool_count`, `skill_count`, the
registered `registry` identities and `variants.legacy` / `variants.deferred`.
Each variant has these fields:

- `agent`, `exposure_policy` (`null` for legacy), `thread`, `task`,
  `run_id`, final `phase`, `error`, `state_error`, `step`, `timed_out`,
  `compactions`. The report's `error` gives the current wait or terminal
  cause from `run.causes`, using its kind when no detail is available.
  A past retry alone leaves it null. `state_error` records a separate
  problem reading the Run's state.
- `provider_usage`: provider token counts from `context.usage`.
  - `input_tokens` and `output_tokens` are sums over the `model.completed`
    events the runner observed; `observed_requests` is how many there were.
  - `latest` is the Run's final `context.usage`.
  - `event_window_complete` is false if the Thread returned its full window
    of 100 events, so earlier requests may be missing from the sums.
- `exposure_bytes` (deferred only): per-request lists of `schema_bytes` (tool
  definitions), `skill_bytes` (resident Skill bodies) and `metadata_bytes`
  (capability index) from `context.usage.exposure`, the final `latest` usage,
  and the Run's load `state` (`context.exposure`).
- `requests`: per-request `step`, `input_tokens`, `output_tokens` and
  `exposure`, including the exposed `[alias, digest]` pairs.
- `tool_calls`: every tool event in `context.history`, in order, with `name`,
  `arguments`, `error` and `dispatch_rejected`. `dispatch_rejected` is true when
  the call was refused because the alias was unavailable, not loaded, or loaded
  only by an earlier call of the same response.
- `capability_calls`: counts of `capability_search`, `capability_describe`,
  `capability_load`, `capability_unload` and `skill_asset_read` calls.
- `selection`:
  - `called`: the model emitted a call to `expected_tool`;
  - `selected`: at least one such call passed the exposure dispatch check. It
    may still have been denied approval, which is the default.
  - `first_call_index` and `first_selected_index` give positions in
    `tool_calls`.
- `human_answers`: each human request the runner answered and its answer, and
  each Tool call approval it decided, with the tool and the answer.

## What the API does not expose

- `context.usage` holds only the latest provider response. Per-request token
  counts come from `model.completed` events, and `GET /api/threads/{id}`
  returns at most the 100 most recent events (see `event_window_complete`).
- Legacy requests record no tool-definition or Skill-body bytes;
  `context.usage.exposure` exists only for `deferred@1` requests. The runner
  does not estimate the legacy values.
- No endpoint returns the tool list or instructions actually sent in a request.
  `exposed` names the deferred Exposure set, but not its text.
- Compaction can remove older tool events from `context.history`; check
  `compactions` before reading `tool_calls` as complete.
