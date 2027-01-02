# Sandboxed code reaches the outside only through an egress gateway to declared services

Decided on 2026-10-16 for #296. Execution Pods keep deny-all networking for ingress and egress, and a Tenant Secret never enters one (ADR 0051). Code that needs an external service reaches it only through an egress gateway: NetworkPolicy lets the Pod reach the gateway alone, and the code addresses the gateway explicitly with the name of a declared external service. The gateway forwards the request to that service's `https` base URL, attaches the service's Tenant Secret, enforces limits and records every request. DNS, raw TCP or UDP and inbound traffic stay closed, and no TLS is intercepted, because the code names the gateway rather than the real destination. On Cloud and Dedicated the gateway runs with the Credential Broker's isolation on Cloud Run; on a self-hosted node it is part of the server.

## Considered Options

- **Only the model mediates**, by fetching into the Working Area with `outbound_get` and sending results out with other tools, as `python_install` already does for wheels. Each exchange costs a model step that resends the whole context, so cost grows with the number of calls times the context size. Rejected as the mechanism; it stays possible for one-off fetches.
- **Code calls Aidash tools from inside the sandbox.** Governance would stay on one path, but nested calls during a running operation make approval waits, recovery and budgets hard. Deferred until the gateway proves insufficient.
- **A transparent proxy that intercepts TLS**, so that any library and URL works under a domain allowlist. The sandbox would have to trust Aidash's CA, certificate pinning would break, and only the destination would be controlled. Rejected.
- **Execution Pods on Cloud Run.** The privileged node guard cannot run there, network control is per service rather than per Pod, and Self-hosted would need a second sandbox. Rejected; Cloud Run isolates the secret-holding gateway, not the code.

## Consequences

- An External service is a Tenant-owned Registry definition that an Agent binds and the Tenant approves through Catalog Approval. Approving it admits anything the code sends to it, as a Run grant for Web search covers queries the approver has not seen, and the approval says so. Individual requests are never approved.
- A sandbox operation authenticates to the gateway with a short-lived token for that operation, limited to the External services bound to the Run. The gateway is reachable only inside the cluster.
- Bodies stream through the gateway without a per-request size limit, so images and uploads pass unchanged. Limits apply per operation (by default 1 GiB sent, 1 GiB received, 1,000 requests, and a 30-second idle timeout). Whoever runs the Deployment sets the maximums, and an External service may only lower them, as with the Retention Rules.
- Each request is recorded without bodies, header values or query contents (only a digest of the query string), so the record shows where data went and how much, not what it was.

## Amendment (2026-10-19, Live previews)

- The package indexes are Built-in External services, and for them alone the gateway rewrites file addresses in index responses (ADR 0071).
- A Live preview's page reaches the External services bound to its Run through the Preview gateway and this gateway, without Tenant Secrets (ADR 0069). A Live preview's Web server holds a gateway token that lasts as long as the Live preview rather than one operation (ADR 0070).

## Amendment (2026-10-26, #310)

- On Cloud and Dedicated the Egress gateway stays in the cluster without read access to any secret. Only the stage that attaches a Tenant Secret runs with the Credential Broker's isolation on Cloud Run, and the gateway forwards to it the requests for External services that carry one (ADR 0095). Execution Pods still reach nothing but the gateway.

## Amendment (2026-11-02, #697)

- An Execution Pod now also reaches the hosts its Scratch Space allows through an HTTPS proxy in the Egress gateway, which records only the host and the bytes (ADR 0111). Declared External services remain the path for requests that carry a Tenant Secret, and they keep path-level records.
- External services are made available to a Scratch Space rather than bound to a Run, and their limits apply per Scratch Space per day instead of per operation. There is no request-count limit.
- TLS is still never intercepted, and Tenant Secrets still never enter an Execution Pod.

## Amendment (2026-11-04, #715)

- Egress avoids the Run lock and checks for a stop during in-flight requests within five seconds (ADR 0112).

## Amendment (2026-11-07, #758)

Each Egress request runs the Continuation Check, and no longer walks what the Run has read. The 30 second Read Recheck does that and withdraws the command when it fails (ADR 0116).

## Amendment (2026-11-16, #738)

ADR 0137: code in an Execution Pod reaches an External service as `http://services.aidash.internal/<service>/<path>` through its own proxy. The `/v1/<operation-token>` route, its per-operation budgets and its Continuation Check are removed. A request is admitted for the newest version that a Catalog Approval for everyone on the Scratch Space's Node covers, and it is stopped while running when that approval is withdrawn.

## Amendment (2026-12-19, #1657)

[ADR 0266](0266-script-tools-and-the-script-sdk.md): registered Script tools, inline Routers and Watchers, App Servers and drafts under test may call Aidash's static App API through the Egress gateway at `http://api.aidash.internal/` using the Script SDK (`aidash`). The gateway attaches the Run and command identity (or the App Pod uses its Viewer Token), so the script holds no secret. Ad-hoc code an Agent writes on the spot remains unable to call Aidash; opening it waits for #1668.

## Amendment (2027-01-02, ADR 0295)

[ADR 0295](0295-rebuild-run-environments-from-scratch-checkpoints.md) adds an explicit plain-HTTP package route on the Egress gateway, `http://<origin>.packages.aidash.internal/<path>`, which the gateway terminates and forwards to `https://<origin>/<path>` over public DNS only after checking Workspace host rules and dependency policy. TLS is still never intercepted: clients opt into the package origin form explicitly, and when a Tenant requires download inspection before installation (`inspect_before_install`), opaque `CONNECT` tunnels from sandbox credentials (`aidash-run-v1`) are refused with `403 egress_inspection_required` while ACP harness credentials (`aidash-harness-v1`) retain `CONNECT` only to their own `vendor_hosts`.
