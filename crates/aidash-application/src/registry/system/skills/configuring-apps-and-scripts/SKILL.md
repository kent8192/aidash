# Configuring Apps and Scripts

Use this Skill to build, test, register, and pin **Script tools**, wire **Duties and events**, or answer a request for a **Tenant App**.

## Steps

1. Inspect existing Collections, Duties, and tools with `tenant_overview`.
2. Approve your own entry with `catalog_review_approve` at Node scope before sandbox work; read the Scratch Space with `scratch_space_configure`.
3. Write Script tools (JSON stdin/stdout) in Python, TypeScript (Deno), or shell. Run `aidash help <topic>` in the Pod for exact SDK/CLI signatures (`data`, `records`, `events`, `tools`, `model`, `agent`, `notify`, `me`, `log`, `effects`, `examples`).
4. Register tested versions with `tool_add` (schemas, `replay`, Declared Effects, dependencies, passing example tests) and approve with `catalog_review_approve`.
5. You have no tool that finds, requests, or places Tenant Apps. Read `apps.md` before you answer such a request.
6. Pin callers to exact `name@version`. Report registered versions and pending approvals.

## Chapters (`skill_read`)

- `sdk-python.md` — Python `aidash` API, env vars, errors, mocking.
- `sdk-typescript.md` — TypeScript/Deno `aidash` API and pure scripts.
- `sdk-shell.md` — `aidash` shell CLI reference.
- `script-tools.md` — Declared Effects, `replay`, tests, app-bundled tools.
- `apps.md` — What to do when someone asks for an app.
- `duties-and-events.md` — Routers/Watchers, triggers, Delayed Events, `allowed_script_tools`.
- `examples.md` — Runnable Python and TypeScript examples.
