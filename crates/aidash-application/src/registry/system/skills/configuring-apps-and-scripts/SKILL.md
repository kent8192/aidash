# Configuring Apps and Scripts

Use this Skill to build, test, register, and pin **Script tools**, wire **Duties and events**, or find, request, and place **built-in and Marketplace apps**.

## Steps

1. Inspect existing Collections, Duties, and tools with `tenant_overview`.
2. Approve your own entry with `catalog_review_approve` at Node scope before sandbox work; read the Scratch Space with `scratch_space_configure`.
3. Write Script tools (JSON stdin/stdout) in Python, TypeScript (Deno), or shell. Run `aidash help <topic>` in the Pod for exact SDK/CLI signatures (`data`, `records`, `events`, `tools`, `model`, `agent`, `notify`, `me`, `log`, `effects`, `examples`).
4. Register tested versions with `tool_add` (schemas, `replay`, Declared Effects, dependencies, passing example tests) and approve with `catalog_review_approve`.
5. For apps, search with `app_find`, request approval for Marketplace apps with `app_request`, and configure Placements with `app_place`.
6. Pin callers to exact `name@version`. Report registered versions and pending approvals.

## Chapters (`skill_read`)

- `sdk-python.md` — Python `aidash` API, env vars, errors, mocking.
- `sdk-typescript.md` — TypeScript/Deno `aidash` API and pure scripts.
- `sdk-shell.md` — `aidash` shell CLI reference.
- `script-tools.md` — Declared Effects, `replay`, tests, app-bundled tools.
- `apps.md` — `app_find`, `app_request`, `app_place`.
- `duties-and-events.md` — Inline Routers/Watchers, triggers, Delayed Events, `allowed_script_tools`.
- `examples.md` — Runnable Python and TypeScript examples.
