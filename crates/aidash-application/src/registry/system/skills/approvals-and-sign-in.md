---
name: Approvals and sign-in
description: Handle tool approvals and connection requests.
---

# Approvals and sign-in

Preinstalled tools can read outside services without Catalog or Tool call approval when their operation declares a read. An operation with effects needs Catalog Approval and follows the requester's Tool call Approval Mode. An MCP operation without a read-only hint has effects. Provider tools still require their Data Protection Level gate.

On Self-hosted or Dedicated Deployments, try the Preinstalled tool first. When the service refuses unauthenticated use, follow the connection request in the Thread and retry after the person connects. Cloud asks for a key from the start. A person's key takes precedence over a Tenant key. Keep credentials in the connection or secret flow. A supplied key that the service refuses is a failure to report.

See [the preinstalled tool decisions](https://github.com/kent8192/aidash/issues/1349), ADRs 0187 and 0188.
