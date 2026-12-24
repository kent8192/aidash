# Configuring Apps and Scripts

Build, test, register, and pin **Script tools**, wire **Duties and events**, and find, author, customize, validate, register, request, and place **Tenant Apps**.

## Steps

1. Inspect Collections, Duties, apps, and tools with `tenant_overview` and `app_find`.
2. Approve your entry with `catalog_review_approve` at Node scope before sandbox work; read the Scratch Space with `scratch_space_configure`.
3. Write Script tools (JSON stdin/stdout) in Python, TypeScript (Deno), or shell. Run `aidash help <topic>` in the Pod for SDK/CLI signatures.
4. Register tested Script tools with `tool_add` and approve with `catalog_review_approve`.
5. For Tenant Apps: reuse existing apps via `app_find` + `app_place` when settings suffice. To build or customize an app, call `app_scaffold` (`template` or `existing`), edit and run `deno test` in the Scratch Space, run `app_validate`, register with `app_register`, open approval with `app_request`, and approve what you wrote with `catalog_review_approve`. Never pick a Serving Version: a person tries the version and puts it into service. Then place it with `app_place`.
6. Pin callers to `name@version` and report registered versions and pending approvals.

## Chapters (`skill_read`)

- `sdk-python.md` — Python `aidash` API, env vars, errors, mocking.
- `sdk-typescript.md` — TypeScript/Deno `aidash` API and pure scripts.
- `sdk-shell.md` — `aidash` shell CLI reference.
- `script-tools.md` — Declared Effects, `replay`, tests, app-bundled tools.
- `apps.md` — `app_find`, `app_scaffold`, `app_validate`, `app_register`, `app_request`, `app_place`.
- `app-spec.md` — `app.json` spec, App Pod constraints, security, HTMX/SSE/bridge, App API GraphQL.
- `app-authoring.md` — Modular `apps/template/` layout, utilities, creating and customizing apps.
- `duties-and-events.md` — Routers/Watchers, triggers, Delayed Events, `allowed_script_tools`.
- `keeping-a-condition-true.md` — Watch a condition, correct it once per item, stop after three tries, hand work to the Conductor.
- `examples.md` — Runnable Python and TypeScript examples.
