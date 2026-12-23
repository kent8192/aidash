# On Cloud, Tenant Secret calls pass an in-cluster gateway and a broker identity separate from Key Material

Decided on 2026-10-26 for #310. On Cloud and Dedicated the application host can only write to the Secret Store (ADR 0002), so a Tenant tool call or an Egress gateway request that carries a Tenant Secret must have the Credential Broker attach the value (ADR 0051, ADR 0054). The Egress gateway stays in the cluster, in the server, without read access to any secret: it keeps admission, limits, recording and package-index rewriting, and forwards to the broker only the requests for an External service with a Tenant Secret. The server sends Tenant HTTP and MCP tool calls to the broker the same way. Tenant Secrets are read by a Cloud Run service and service account of their own, never by the identity that reads Key Material. Each call carries a Tenant Secret Capability Token, a kind distinct from provider tokens, that names the Tenant, the Tenant Secret and its version, the destination as an origin and path prefix, and the methods allowed. The broker forwards only paths under that destination.

## Considered Options

- **Move the whole Egress gateway to Cloud Run.** Execution Pods would need egress to Google's private API addresses, which every Google API shares, so sandboxed code could write to any Cloud Storage bucket. Rejected.
- **One broker identity for Key Material and Tenant Secrets.** Fewer resources to bootstrap, but a fault in a forwarder that sends to Tenant-chosen hosts and streams would reach provider keys. Rejected.
- **Extend the provider token's claims.** Confusing the two kinds would send a value to the wrong place, so they are kept apart by type and audience. Rejected.
- **Sign server-issued tokens with the worker's key.** Simpler IAM, but the broker could not tell issuers apart or stop one alone. Rejected: the server has its own KMS key, and the broker accepts both.

## Consequences

- Operation, Live preview and stdio-session tokens stay inside the gateway and are revoked through the database. Toward the broker, the gateway mints a 60-second token per request, cached for about 50 seconds per operation and External service. Streams that start with a valid token may run to the call's deadline, as in ADR 0005.
- The broker writes a `secret_call` log, and Aidash records the Tenant Secret, its version and the destination host on tool invocations and Egress requests, never values, header values or bodies.
- Errors that a person can repair (`secret_unavailable`, `secret_destination_refused`) are distinct from Deployment Administrator faults (`broker_unavailable`, `broker_rejected`). None falls back to a direct call or to reading the secret.
- Self-hosted is unchanged: the server reads the value and calls directly, with the same destination checks as the broker.

## Duty webhook signature verification (#1467, Q88)

- Cloud and Dedicated keep one signing secret per webhook trigger in Secret Manager. The server writes each version and publishes its numeric pin on the trigger. Publishing the pin switches subsequent deliveries to the new version. The server disables the previous version after publication and retries any earlier versions on the next rotation. The signing value is returned only when created or replaced.
- The Tenant Secret broker verifies the raw body, bounded by the existing 256 KiB Duty event limit, and the signature header. Its 60-second Webhook Verification Capability Token binds the Tenant, trigger and numeric version. It has its own token type and audience. The broker accepts the server's signing key for this operation and reads the exact version without a payload cache.
- The response contains only the verification result. The broker records a `webhook_verify` event with Tenant, trigger and result. It omits the body, signature and signing value. An unavailable verification path returns a retryable HTTP 503 to the webhook sender.
- Webhook resources use the `webhook-` namespace inside the existing environment-specific `-tsec-` prefix. The broker uses its existing `secretmanager.versions.access` grant on that prefix. Only the server's write identity creates and retires versions. The provider broker's scope stays separate.
- Self-hosted verifies using its encrypted PostgreSQL Secret Store.
