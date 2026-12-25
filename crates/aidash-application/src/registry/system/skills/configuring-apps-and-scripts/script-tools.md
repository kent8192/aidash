# Authoring Script Tools

A **Script tool** is a transport of the existing Registry `tool` kind — there is no separate definition kind. It reads a single JSON value from **stdin**, writes a single JSON value to **stdout**, and writes diagnostics or structured logs (`aidash.log.*`) to **stderr**.

## Supported languages and execution contract

- **Tenant-authored Script tools:** Python, TypeScript (Deno), or shell.
- **App-bundled Script tools:** Python or TypeScript (Deno) only — shell is disallowed.
- One call may take 600 s and write 8 MiB to stdout. A call that a person makes from a Tenant App screen stops when the HTTP request ends.
- Every caller pins an exact version, e.g. `normalize-invoice@1.2.0`. Publishing a newer version never changes existing callers; switching or rolling back means updating the caller's version pin.
- A pure Script tool (no Declared Effects) has no network and no credential, so it cannot use the App API: no Records, no events, no other Script tool. It returns the same output for the same input, version, and base image. Each invocation record stores the image it ran in.

## Dependencies

Declare dependencies at registration time as `{"ecosystem", "name", "version", ...}`. Aidash fetches each file once, checks it against your digest, and stores it with the version. Nothing is downloaded at run time.

- **Python:** `ecosystem` is `pypi`, with a `sha256` digest. A package with native code that the base image lacks is refused.
- **TypeScript:** `ecosystem` is `npm` or `jsr`, with an `integrity` or `sha256` digest. A package with a native addon is refused.
- **Shell:** no dependencies. Use the programs of the base image.
- List every package, including the ones your packages need themselves. All files of one version together stay within 16 MiB.

## Declared Effects (unified vocabulary)

Script tools and Tenant Apps share one Declared Effects list:

| Effect                 | Grants                                                                               | Bundled app tool?                               |
| ---------------------- | ------------------------------------------------------------------------------------ | ----------------------------------------------- |
| _(empty list)_         | `pure` — no access outside itself; Deno runs with zero `--allow-*` flags             | Allowed                                         |
| `records:read`         | Query, get, inspect versions, and aggregate Collection Records                       | Allowed                                         |
| `records:write`        | Insert, merge-patch update, soft delete, restore, and batch write Records            | Allowed                                         |
| `aidash:tasks`         | Read Tasks and Cards                                                                 | Allowed                                         |
| `aidash:runs`          | Read Runs, timings, costs, and output references                                     | Allowed                                         |
| `aidash:drive`         | Read Drive metadata and stream content                                               | Allowed                                         |
| `aidash:people`        | Read members (no email) and approved Agents                                          | Allowed                                         |
| `aidash:duties`        | Read Duty definitions and firings (no payloads)                                      | Allowed                                         |
| `aidash:decisions`     | Read acting person's pending decisions (no question text)                            | Allowed                                         |
| `aidash:spend`         | Read spend and Budget usage in view                                                  | Allowed                                         |
| `aidash:settings`      | Read allowlisted viewer, Tenant, and Node settings                                   | Allowed                                         |
| `notify`               | Send a notice to the acting person's bell (no recipient parameter)                   | Allowed                                         |
| `events:emit`          | Send, schedule, and cancel events on a topic (`aidash.events`)                       | Allowed                                         |
| `external:<service>`   | Call an approved External service at `http://services.aidash.internal/<service>/...` | **Disallowed**                                  |
| `model:<name>`         | Call a named catalog-approved model via `aidash.model.generate` (no default model)   | Allowed (checked vs Node approvals at run time) |
| `agent:<name\|policy>` | Run or start an approved Registry Agent or Generated Agent via `aidash.agent`        | **Disallowed**                                  |

Name a model or a Registry Agent by its id (`agent:reviewer`, any approved version) or by its exact version (`agent:reviewer@1.0.0`). Any undeclared call is refused. Inside one Execution Pod, the per-command credential is a convention rather than an OS-level isolation wall (ADR 0136); the outer walls (acting person's authority, Node scope, version approval, and Budget) always hold.

## Data flows: reading outside the Node

A Script tool reads and writes in the Node its Run works on. To use data of another Node, declare `data_flows`, one entry per destination:

```json
"data_flows": [
  { "read": ["aidash:tasks"], "to": "bell" },
  { "read": ["aidash:tasks"], "to": "collection:follow" },
  { "read": ["aidash:tasks"], "to": "topic:reports.follow.*" },
  { "read": ["aidash:tasks"], "to": "collection:measurement", "coverage": "complete" }
]
```

- A Tenant Administrator approves each source Node for each destination on the tool's page or the app's administration page. An approval holds for that exact version only. Until then the tool sees only its own Node.
- After reading another Node, the Run may write only to destinations approved for **every** source it read. Everything else is refused: log lines, calls of other tools, other Collections and topics. Read only the Nodes an output needs, and use one call per output when approvals differ.
- The call must then return nothing: `null`, `[]`, `{}`, or `{"action": "act"}` / `{"action": "drop"}` from a Router. Any other result ends the call as failed and is not kept.
- `coverage: "complete"` is for a number about the whole Tenant. Read with `tasks(coverage="COMPLETE")`, all pages, without `node`, `filter` or `sort`. It fails with `UNPROCESSABLE` when anything is hidden or not approved; record a failure then and never a number from the visible part.
- The call sees no files of its Task Pod: `/work`, `/scratch` and `/tmp` are empty and vanish when it ends, and everything else is read-only. Keep state in Records.
- A tool with data flows cannot declare `external:`, `model:` or `agent:` effects. The flows apply when the call runs alone: as a Duty's Router or Watcher tool, or called by another script; not from an Agent's own Pod or an app's screen.

## `replay` and idempotency (ADR 0106)

Declare `replay` explicitly when registering a Script tool with `tool_add`:

- `"read_only"` — Changes nothing; safe to retry and exempt from per-call approval. It cannot stand beside `records:write`, `notify`, `events:emit`, or `agent:<name|policy>`: registration refuses that.
- `"idempotent"` — Carries and honors an idempotency key so retries after an uncertain outcome cannot duplicate effects.
- `"unsafe"` — Side effects are not deduplicated; an uncertain outcome stops for human reconciliation instead of silent replay.

Never infer replay safety from versioned code alone. Pass `idempotency_key` / `idempotencyKey` / `--idempotency-key` to the SDK calls that take one (`data.records.insert`, `update`, `delete`, `restore` and `batch`, `events.send`, `events.send_later`, `tools.call`, `model.generate`, `agent.run`, `agent.start`) whenever a tool may retry. The same key with other input is refused. `events.cancel` takes no key: a repeat finds nothing left to cancel, unless an event with the same topic and key was scheduled in between.

A call from a script never waits for a person. If the called tool needs a person's approval, the call is refused with the reason.

## Example tests and registration workflow

A Script tool version is registered by `tool_add` only if **every example test passes**:

1. Test the script locally in the Scratch Space with `shell`, `code_interpreter`, or `apply_patch`.
2. Include input/output schemas, Declared Effects, `replay`, dependencies, and representative example tests.
3. For a Script tool calling `aidash.model.generate`, supply mocked model responses in `mock_models` of every example test so registration stays deterministic and costs nothing.
4. Call `tool_add`, inspect any rejected test or schema error, and fix the draft.
5. Call `catalog_review_approve` on the exact registered id and version (and target Node scope).
6. Inspect Declared Effects, example test results, invocation records, and the "try it" action on the Registry tool page.

Direct API or dashboard calls with no Run and no App Pod execute inside **Script Runner**, a model-less Built-in agent with only `shell` and `code_interpreter`, acting as the caller after Tenant approval.

## App-bundled Script tools

A Tenant App package may bundle Python or TypeScript (Deno) Script tools:

- Registered as normal Script tools under `<app>.<tool>` at the app's version, approved together with the app version (Approval Review lists each bundled tool's Declared Effects), and removed when that app version is removed.
- Built-in apps' bundled tools are built-in and need no approval.
- Example tests run when imported into a Tenant.
- Bundled tools may **not** declare `external:<service>` or `agent:<name|policy>`, and Tenant Apps never call Tenant-authored Script tools.
- When called from an app screen, a bundled tool runs in the App Pod as the viewer within the Placement's scope; when called from an Agent or Duty template, pin `<app>.<tool>@<version>`.
