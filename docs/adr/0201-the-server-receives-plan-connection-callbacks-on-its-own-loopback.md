---
status: accepted
---

# 0201. The server receives Plan Connection callbacks on its own loopback

Decided on 2026-12-10 (#1475). This ADR supersedes the paste-only browser path of ADR 0031. Everything else in ADR 0031 still holds: the desktop relay, the server-held `state`, `nonce` and PKCE verifier, and the rule that only the session that started an authorization may complete it.

Updated on 2026-12-12 after review of #1485. The initiating session must now redeem a one-time receipt from the browser that returned from consent.

When a dashboard starts an authorization without a desktop port, the server binds a one-shot HTTP listener on `127.0.0.1`. The OS picks the port. The server keeps the socket open while it reserves the authorization. The pending row, listener, and any captured URL share one 15-minute deadline. The listener accepts only a `GET /auth/callback` with a single matching `state`. It closes after the first match. A new start replaces the previous attempt for that session, Tenant, subject, and provider. A committed disconnect retires that owner's attempts across sessions, even when the owner had no connection yet.

The starting session and the consenting browser can be different. Someone can send their authorization link to the person at the server's machine and keep polling. The state, nonce, and PKCE verifier would all match that request. Polling alone would give the sender the other person's grant.

The callback page sends a random, single-use receipt to its opener with `postMessage`. The server sets the target to the configured dashboard origin. The page never redirects or includes the callback URL in the message. Its policy permits only the receipt script with a fresh nonce. The dashboard checks the popup window, the loopback origin including the port, and the attempt ID. The ID is the digest of the fresh state and conveys no authority.

The starting tab polls `POST .../authorizations/received` every two seconds. Without a valid receipt, a poll can only check whether that session's attempt is pending. Redemption requires both the receipt and the authenticated initiating session, Tenant, subject, and provider. Redemption and paste consume the same pending row before exchange. A missing or consumed attempt returns HTTP 409 so the dashboard can refresh connection status without signing out. After a lost response, the tab checks the attempt without a receipt before it retries.

The owner can still paste the callback address if the browser runs elsewhere or loses contact with the opener. The server checks the address against the stored redirect URI. If binding fails or all 64 socket permits are in use, the server uses the fixed paste port. Captured addresses have a separate limit of 256. At that limit the callback page asks the owner to paste.

## Considered Options

- Keep paste as the only browser path (ADR 0031). Rejected: owners on the machine that runs the server, the common Self-hosted case, still had to copy an error page's address by hand.
- Let the listener complete the exchange and redirect to the dashboard. Rejected: the callback has no session, so it would drop the same-session rule. Storing the identity in the pending row would need a migration and would still accept a callback from another person's browser. A redirect target would also need its own open-redirect checks.
- Listen on the fixed paste port 1457. Rejected: two pending authorizations, or any other program on that port, would collide.

## Consequences

- The listener runs outside the HTTP router, so no access log or trace records the callback URL or its single-use code.
- Only the process that started the authorization holds the socket and any captured URL. It checks the pending row in the shared database every two seconds and again before issuing a receipt. A replacement, completion, or disconnect on any replica removes that row. On observing the deletion, the listening process closes the socket and discards any capture. A database error at callback time leaves paste available. A dashboard poll can also reach a replica without the capture, in which case the owner can paste the callback address.
- A reconnection reuses the connection's issued client with a new loopback port. OpenAI allows any port on `127.0.0.1` for these clients (ADR 0031), and only a live reconnection confirms it.
