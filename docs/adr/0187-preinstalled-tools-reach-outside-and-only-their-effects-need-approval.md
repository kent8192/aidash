# Preinstalled tools reach outside, and only their effects need approval

Decided on 2026-12-05 for #1349. This supersedes the per-Tenant approval of outside-reaching Built-ins in ADR 0034, the Catalog Approval of Provider tools in ADR 0103, the opt-in Tool call approval of Page reading in ADR 0138, and the sentence of ADR 0154 that keeps `outbound_get` on its own approval flow.

People expect an Agent to read the Web, search, and open their GitHub, drives and mail without first asking an administrator. Built-in definitions work inside Aidash or inside an Execution Pod. A tool whose work is reaching something outside the Deployment is a Preinstalled tool instead. The Deployment seeds Preinstalled tools into every Tenant Registry, as it seeds Built-ins (ADR 0033), without the Marketplace and without a new Registry kind. Page reading, `outbound_get`, the OpenRouter Provider tools, Web request, Web search and the first-wave connectors are Preinstalled tools. The Agent Browser stays a Sandboxed Built-in because it runs in the Execution Pod (ADR 0163).

Approval follows the effect of each operation, not the tool. An operation that only reads needs neither a Catalog Approval nor a Tool call approval. An MCP operation reads when its server marks it `readOnlyHint: true`. A missing hint means the operation has effects. GET and HEAD of Web request read; its other methods have effects. An operation with effects needs a Catalog Approval, which the Tenant Configurator may give, and a Tool call approval under the requester's Approval Mode. Provider tools keep their Data Protection Level gate; only the approval changes. Every call, read or not, is recorded in the Run's Context Journal, which is how a leak through a read is traced.

A Tenant Administrator can switch a Preinstalled tool off for the Tenant. Switched off, no Agent can call it. It cannot be deleted, and the Deployment's re-seeding does not switch it back on.

Mail send operations are removed from the exposed tool list rather than forbidden by instruction. Preinstalled and connector tools are exposed deferred (`deferred@1`), so a request carries their names, not their schemas.

No fixed size or time cap applies to Web request (ADR 0146, ADR 0150). Responses stream to storage, what does not fit the context goes to the Context Journal, bytes count toward the Budget, and contention is shared as in the Egress gateway. Each redirect is checked again for a public address.

## Considered options

- Keep a Catalog Approval for every outside-reaching tool. Rejected: a new Tenant could not read a page until an administrator acted, and the approval says nothing about what the call changes.
- Trust only a list Aidash keeps of read operations. Rejected for MCP servers, whose operations change without notice; the server's own hint, with a missing hint read as an effect, is the safer default.

## Amendment (2026-12-19): Preinstalled tools are not limited to outside-reaching tools

"Preinstalled tool" does not inherently mean "reaches outside the Deployment". A Preinstalled tool is any tool the Deployment seeds into every Tenant Registry so it is available by default (unless specified otherwise), cannot be deleted by a Tenant, and can be switched off and back on by a Tenant Administrator (`disabled_preinstalled_tools`) without Deployment re-seeding overriding that choice.

Preinstalled tools therefore divide into two classes:

- **External Preinstalled tools** (such as Page reading, `outbound_get`, Web request, OpenRouter Provider tools and connectors): keep the outside-reaching approval rules above (read-only operations need no approval; operations with effects need Catalog Approval and Tool call approval) and the refusal-driven sign-in rule in [ADR 0188](0188-a-preinstalled-tool-asks-for-sign-in-only-when-a-call-is-refused.md).
- **Internal Preinstalled tools** (such as the Built-in Memory `Memory Lookup` and `Memory Edit` tools in [ADR 0241](0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md)): act inside Aidash, expose under `deferred@1`, respect `disabled_preinstalled_tools` before any Built-in fast path (so a Built-in classification never bypasses Tenant disablement), do not fall back to external MCP `readOnlyHint` classification, and define their own confirmation and authorization contracts in their governing ADR.
