# Authoring Script Tools

A **Script tool** is a transport of the existing Registry `tool` kind — there is no separate definition kind. It reads a single JSON value from **stdin**, writes a single JSON value to **stdout**, and writes diagnostics or structured logs (`aidash.log.*`) to **stderr**.

## Supported languages and execution contract

- **Tenant-authored Script tools:** Python, TypeScript (Deno), or shell.
- **App-bundled Script tools:** Python or TypeScript (Deno) only — shell is disallowed.
- Command limits are the existing Deployment defaults (600 s timeout, 8 MiB stdout). Calls made from a Tenant App screen stop when the HTTP request ends.
- Every caller pins an exact version, e.g. `normalize-invoice@1.2.0`. Publishing a newer version never changes existing callers; switching or rolling back means updating the caller's version pin.
- Pure Script tools (no Declared Effects) return the same output for the same input, version, and base image. Each invocation record stores the image it ran in.

## Dependencies

Declare dependencies at registration time. Aidash fetches and stores them once in the registered version (or at release build for built-in apps). Nothing is downloaded at run time. A Python package requiring native code missing from the base image is refused.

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
| `external:<service>`   | Call an approved External service at `http://services.aidash.internal/<service>/...` | **Disallowed**                                  |
| `model:<name>`         | Call a named catalog-approved model via `aidash.model.generate` (no default model)   | Allowed (checked vs Node approvals at run time) |
| `agent:<name\|policy>` | Run or start an approved Registry Agent or Generated Agent via `aidash.agent`        | **Disallowed**                                  |

Any undeclared call is refused. Inside one Execution Pod, the per-command credential is a convention rather than an OS-level isolation wall (ADR 0136); the outer walls (acting person's authority, Node scope, version approval, and Budget) always hold.

## `replay` and idempotency (ADR 0106)

Declare `replay` explicitly when registering a Script tool with `tool_add`:

- `"read_only"` — No side effects; safe to retry and exempt from per-call approval only when truly read-only.
- `"idempotent"` — Carries and honors an idempotency key so retries after an uncertain outcome cannot duplicate effects.
- `"unsafe"` — Side effects are not deduplicated; an uncertain outcome stops for human reconciliation instead of silent replay.

Never infer replay safety from versioned code alone. Pass `idempotency_key` / `idempotencyKey` / `--idempotency-key` through downstream SDK calls whenever a tool may retry.

## Example tests and registration workflow

A Script tool version is registered by `tool_add` only if **every example test passes**:

1. Test the script locally in the Scratch Space with `shell`, `code_interpreter`, or `apply_patch`.
2. Include input/output schemas, Declared Effects, `replay`, dependencies, and representative example tests.
3. For a Script tool calling `aidash.model.generate`, supply mocked model responses (`AIDASH_SDK_MOCK_MODELS` semantics) in every example test so registration stays deterministic and costs nothing.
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
