---
status: accepted
---

# 0201. The server receives Plan Connection callbacks on its own loopback

Decided on 2026-12-10 (#1475). This ADR supersedes the paste-only browser path of ADR 0031. Everything else in ADR 0031 still holds: the desktop relay, the server-held `state`, `nonce` and PKCE verifier, and the rule that only the session that started an authorization may complete it.

When a dashboard starts an authorization without a desktop port, the server binds a one-shot HTTP listener on `127.0.0.1`. The OS picks the port, and the server puts it in the redirect URI. OpenAI allows any port there, so this cannot collide with Codex CLI's 1455 or with another pending authorization. The listener lives only while its authorization is pending, at most 15 minutes. It accepts only `GET /auth/callback` whose single `state` hashes to its own authorization. Then it answers with a static "return to Aidash" page and closes. A newer start of the same session, Tenant, subject and provider replaces it, as the newer pending row replaces the older one.

The listener only captures the callback URL. The dashboard tab that started the authorization polls `POST .../authorizations/received` with its own session. When a URL has arrived, the server completes the connection through the same path a paste uses. The poll answers `completed: null` until then. The 127.0.0.1 request carries no Aidash session, so completing on it would lose the same-session check. Someone with an account on the same server could then send their authorization link to the person at the server's machine and receive that person's ChatGPT grant.

Paste remains the fallback. When the browser runs on another machine, the callback cannot reach the server's loopback, so the dashboard keeps the paste form behind a "not completing automatically?" disclosure. The paste is checked against the stored redirect URI, so it works with the random port. Paste and listener consume the same one-shot pending row, so only one of them completes. The server also falls back to the fixed paste port when it cannot bind a port or already holds 64 listeners.

## Considered Options

- Keep paste as the only browser path (ADR 0031). Rejected: owners on the machine that runs the server, the common Self-hosted case, still had to copy an error page's address by hand.
- Let the listener complete the exchange and redirect to the dashboard. Rejected: the callback has no session, so it would drop the same-session rule. Storing the identity in the pending row would need a migration and would still accept a callback from another person's browser. A redirect target would also need its own open-redirect checks.
- Listen on the fixed paste port 1457. Rejected: two pending authorizations, or any other program on that port, would collide.

## Consequences

- The listener runs outside the HTTP router, so no access log or trace records the callback URL or its single-use code.
- The capture lives in the server process that started the authorization. When several server processes share one origin, a poll can reach a process without the capture; the paste fallback still completes the connection. Plan Connections are Self-hosted only, and those usually run one server process.
- A reconnection reuses the connection's issued client with a new loopback port. OpenAI allows any port on `127.0.0.1` for these clients (ADR 0031), and only a live reconnection confirms it.
