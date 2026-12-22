---
status: accepted
---

# 0196. Outside failures are typed, not flattened

Decided on 2026-12-09 in the #1428 grilling (decisions 1, 2, 5 and 6).

`Error::External(String)` held most failures of outside calls, about 670 of them across seven crates. Converting an error to it kept only its text. During the OCR benchmark, a Runner refusal reached the logs as `External("stale_generation: Task Pod placement has changed")`. That line named no route, Task, Pod or generation. Code that wanted the kind of failure matched on substrings such as `runner_disk_full`.

## Decisions

- **`External(String)` is removed** from both the application and server error types. The `flattened-errors` static check (`scripts/static_checks.py`) keeps it from coming back; Clippy's `disallowed-*` lints cannot name an enum variant.
- **A Runner refusal stays a Runner refusal.** It keeps the code and message, plus the call it answered: route, HTTP status, Task, Pod, the Pod and Task generations, the trace id, and the Runner's own `detail` (such as the generations it compared).
- **Other outside calls become `Upstream { service, operation, source }`.** `service` is a closed enum, and the original error stays the `source` so its chain survives. Sources that would carry secrets or URLs are reduced before they are stored.
- **Failures that are not outside calls get variants named for what happened**, such as a broken invariant, an unavailable dependency or contention. They are not filed as "external".
- **What a Tenant sees does not change.** API bodies keep their text, and the typed detail goes only to logs. `x-request-id` lets a Tenant's report be matched to the log line.
- **Recovery treats the new variants as it treated `External`** until a deliberate change says otherwise, so retries and failures keep their behaviour.

## Considered options

- **Keep the string and add context to it.** The benchmark's temporary patch did this. It still forces callers to parse text, and every new field changes what a Tenant sees.
- **Type only the Runner path.** The Runner path was the urgent one and lands first, but the other 600-odd sites have the same flaw.

## Consequences

- Matching on failure kinds uses codes and variants, not substrings.
- The change lands in two pull requests under #1428: first the Runner path, then the rest.

## Amendment on 2026-12-20 (#2075)

[ADR 0253](0253-task-settlement-typed-failures-and-deliverable-lineage.md): Typed technical failure provenance extends beyond Runner and Upstream intake across Goal judge, Tool, Authority (`Error::ForbiddenBecause(ForbiddenReason)`, while uses of the older `Error::Forbidden` may only become fewer), Fold, Drive publication, Placement, Budget, Context, Database, Task Settlement, and Conductor boundaries through a nested, origin-indexed `BoundaryFailure` enum (kept distinct from logical outcomes such as `could_not` and `goal_impossible`), explicit non-retryable `UnknownProtocol` handling, exhaustive boundary mappers, and three-tier disclosure.
