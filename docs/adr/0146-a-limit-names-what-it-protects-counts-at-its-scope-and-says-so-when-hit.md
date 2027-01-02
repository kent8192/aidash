# A limit names what it protects, counts at its scope and says so when hit

Decided on 2026-11-24 in the #996 grilling (umbrella Issue #1117). The Runner kept a pool of 16 workers per Scratch Space for Background starts and for the watchers of processes that commands leave running. It did not cap the processes in the Pod: a foreground command could leave a process running while its watcher queued behind a saturated pool. When the pool was busy, a new Live preview or stdio MCP start waited without a reason and then failed with a generic error. Nobody had decided on 16. It was the size of a thread pool split off in a fix so that Background processes stopped starving foreground commands. It counted per Scratch Space, while the threads and `kubectl exec` streams it spent belong to the whole Runner. A sweep of the code found about 40 more numbers like it. Most of them have no stated reason, and many were added in one bulk commit. Some make callers wait without a reason, for example two knowledge searches for the whole process. Some cut data off without saying so, such as Tool Asks past 100, where the newest are dropped. Some report the wrong cause: a busy media decoder tells the person their file is broken. ADR 0143 removed the limits that only stop Agents from growing. This decision covers every other limit: threads, connections, counts, pages and waits.

## Decisions

- **A limit names what it protects**: a resource such as Runner threads, database connections, Pod memory or a model's context, or a cost a person must not pay unknowingly. "Keep it small" is not a resource. The reason is written next to the number, in a comment, an ADR or the operations docs.
- **A limit counts at the scope of what it protects.** A Runner-wide resource is counted for the whole Runner. A per-Pod resource is counted per Pod, and one Tenant's work is counted per Tenant. Where Tenants share a resource, one Tenant must not be able to take all of it without the limit saying so.
- **A limit says so when hit.** A caller over it gets a refusal, or a waiting state it can see, that names the limit and its value and, where it can act on it, what holds the limit. A read that stops early pages on or says it was cut. A limit is never reported as another cause, never waits without a reason, and never cuts silently.
- **A limit that cannot meet all three is removed or rebuilt.** Removing it is preferred when the resource is already bounded somewhere else, for example by the Pod's process limit, a connection pool or a Budget.
- **New and changed limits follow this rule.** Existing ones are brought in line through #1117 and its sub-Issues, one pattern at a time.

## Considered Options

- **Keep each limit and explain it in its refusal.** This was the first answer in #996, which kept the 16 and made a start over it say why. It was rejected: a well-worded refusal of a limit that protects nothing still stops work for nothing.
- **Review limits case by case without a rule.** Rejected. Without a rule, a limit is added whenever a number feels safe, and nobody can tell later whether it is still needed.
- **Make every limit configurable.** Rejected. A setting moves the guess to the operator without saying what the number protects.

## Consequences

- #996 removes the per-Scratch Space limit of 16 Background processes and watches them per Pod. The Pod's process limit stays, and a start that hits it says so.
- Limits that already refuse with a typed reason naming the limit, but lack a stated basis for the number, are left until their area is next touched.
- Reviews of new code ask the three questions of every new number that bounds work or data.
- Extends ADR 0143.

## Amendment: costs and capacity are settings, fixed resources are computed (#1168, 2026-11-30)

The #1168 grilling found that "Make every limit configurable" above was rejected for the wrong reason in one case. A limit on a cost or a capacity the Deployment pays for has no right number in the code: only the operator knows how much storage or disk the Deployment has. A limit on a fixed resource does have one, and a setting would only let an operator get it wrong.

- **A limit on a cost or capacity the Deployment pays for, such as storage or disk, has no fixed number.** It is a Deployment setting with a per-Tenant override, and only Deployment Administrators set it. Unset means no limit. Tenant storage (`retained_bytes`) and the Scratch Space ceiling (`scratch_capacity_bytes`) are such limits; they are set through `/api/capacity-limits` and the `[deployment]` settings, and a Tenant's override comes before the Deployment's value. The Local object store's volume percentage (`object_storage_full_percent`, default 90) is a Deployment setting measured on the volume the store lives on.
- **A limit on a fixed resource is computed from that resource and is not a setting.** A command's length follows the kernel's argv limit (`COMMAND_BYTES`, half of `MAX_ARG_STRLEN`). What one `file_read` call or search page returns follows the model's window: an eighth of it in tokens, converted with the harness's estimator, between 16 KiB and 1 MiB. Memory a whole value must fit in is such a resource too: one inference holds at most `MEDIA_MEMORY_BYTES` (256 MiB, a quarter of the worker's 1 GiB for about four in-memory copies) of selected media; a Reference Document keeps at most `TEXT_BYTES` (256 MiB, a quarter of PostgreSQL's 1 GiB allocation limit) of text and an image of at most one upload part (`IMAGE_BYTES`, 16 MiB, whose basis is API memory). A file past these is read as a Reference file or a Drive file, in parts.
- A limit the operator could only lower, such as `ContentLimits`, is removed: its numbers either follow one of the two rules above or go.
- The refusals name what they measured: `STORAGE_QUOTA` names the usage a write would reach and the limit, `object_storage_full` names the volume and its usage, and a Scratch Space volume the cluster cannot provision is refused with the cluster's reason (`volume_unprovisionable`).

## Amendment for #1512

[ADR 0208](0208-images-the-model-was-shown-stay-in-the-runs-history.md) defines how selected media stay in Run history. The Registry can declare a provider's image count limit. The Run applies that limit and the worker memory limit when it decides which retained media fit.

## Amendment (2026-12-19, #1933)

- [ADR 0245](0245-provider-responses-are-the-only-context-and-output-limits.md) separates `file_read` (`Registered Context Window / 8` bytes clamped to `16 KiB..=1 MiB`) and Reference Document full-versus-TOC delivery from inference token estimation into deterministic, Run-fixed byte rules decoupled from Reply Room.
- [ADR 0246](0246-worker-inference-streams-media-under-a-process-wide-memory-budget.md) (#1957) keeps per-step `MEDIA_MEMORY_BYTES` (256 MiB) only until Layer 1 streaming lands, then retires it in favor of reopenable streaming media handles and a process-wide worker working-memory budget integrated with Step Admission (ADR 0153) plus a dedicated disk-backed spool volume with explicit `ephemeral-storage` bounds.

## Amendment for #1658

[ADR 0267](deprecated/0267-tenant-apps-and-app-placements.md) adds no new fixed limit on the number of App Pods, no fixed limit on `always_on` apps, and no idle timeout clock for App Pods. It adds one fixed limit: an app package is at most 64 MiB, because an App Pod and the server hold it in memory, and an install above it is refused with the limit named. App Pod reservations follow use like Task Pods ([ADR 0206](0206-execution-pods-reserve-what-they-use-and-keep-their-capacity-as-the-ceiling.md)). When cluster room runs short, the App Pods idle longest stop first (LRU eviction), and an idle App Pod never keeps a node from being removed. A Tenant Administrator may mark an app `always_on`, which means it is evicted last rather than exempt from eviction. Pod readiness waits reuse Live preview's existing 120-second limit; lifecycle timings are 60 seconds for Serving Version drain and withdrawal stop, and 5 minutes for closing `/_aidash/events` while a tab is hidden.
