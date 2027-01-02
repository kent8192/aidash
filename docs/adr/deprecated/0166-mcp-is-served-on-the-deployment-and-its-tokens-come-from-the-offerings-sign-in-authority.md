---
status: superseded by ADR 0297
---

# MCP is served on the Deployment, and its tokens come from the Offering's sign-in authority

Decided on 2026-11-29 in the #121 grilling (Issues #1207, #1208 and #121). Outside harnesses reach Aidash Agents through the Harness Bridge. Claude Code and Codex are MCP clients that support remote streamable HTTP servers with OAuth. ACP clients launch a local command over stdio.

## Decision

- **`/mcp` on the Deployment is the single outward entrance.** The MCP entrance lives on the Aidash server. The ACP entrance is a local command, `aidash-connect acp`, that is itself an MCP client of `/mcp`. There is no server-side ACP endpoint.
- **Tokens come from the Offering's sign-in authority.**
  - **Cloud:** the shared Authentication Server issues `/mcp` tokens. ADR 0083's "initially accepts only first-party Aidash clients" is lifted for MCP clients only. First-party clients keep their current rules.
  - **Dedicated and Self-hosted:** these keep independent sign-in, so the Deployment's own server is the authorization server for `/mcp`. It authenticates the person through its existing dashboard sign-in.
- **Rules shared by every Offering**
  - Clients register only through Client ID Metadata Documents.
  - A token acts as the signed-in person and is valid only at that Deployment's `/mcp`.
  - Access tokens last 5 minutes. Refresh lasts 30 days idle and 90 days absolute, and refresh tokens rotate in families as in ADR 0087.
  - The person can list the clients they authorized and revoke each one.

## Considered Options

- **A local bridge for MCP too, signing in like Desktop.** Rejected by the owner. A remote entrance needs no install, and Claude Code and Codex already support remote OAuth servers.
- **A product-local authorization server on Cloud as well.** Rejected: Cloud already runs a shared OAuth server, and a second one would duplicate sign-in, revocation and refresh-family rules.
- **Pasted Subject Credentials on Self-hosted.** Rejected by the owner in favour of the same sign-in experience on every Offering.

## Consequences

- The Open Core gains an OAuth authorization server limited to `/mcp`. Enterprise extends the shared Authentication Server with a third-party client class.
- The authorization server fetches metadata documents from URLs that unauthenticated clients supply. #1207 fixes the fetch rules: HTTPS, public addresses under the Keyless private-origin rule, 5 s, 64 KiB, no redirects.
- Subject Credentials stay unscoped (ADR 0131). The `/mcp` audience restriction applies only to these tokens.
