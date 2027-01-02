# Desktop validation — 2026-12-30

Implementation checkout: `feat/workspace-coordination-p2-web`, based on
`a07b644c0a3b`. These are local results for the working tree, not hosted CI or
release evidence.

The client now shows Tenants with several Workspaces, one Registry for each
Tenant, and the Configurator. No server offered their API yet, so these runs used
the server in memory of `web/tests/workspace-server.ts`.

## Verified

| Check                                        | Result                                   |
| -------------------------------------------- | ---------------------------------------- |
| Shared production Web build                  | Passed                                   |
| Web unit tests                               | 217 passed                               |
| Web UI regression suite                      | 213 passed                               |
| Desktop browser suite (transport and app)    | 18 passed                                |
| Native Rust tests on macOS                   | 54 passed                                |
| Native Clippy and Rust formatting            | Passed with warnings denied              |
| ESLint and Prettier                          | Passed for `web` and `desktop`           |
| macOS native suite (WebdriverIO)             | 6 passed across three distinct processes |
| Linux native smoke, including its own report | Passed; details below                    |

macOS: 27.2.1, arm64. Linux: Debian 12.14 container on arm64, Xvfb,
WebKitGTK 2.50.6 and GNOME Keyring 42.1. Tauri Rust/API/CLI 2.12.1; native
credential adapter keyring 3.6.3. The Rust lockfile is included with the sources.

Both native suites run the actual Tauri binary with embedded production assets
and open the shared Task of `desktop/tests/scene.mjs`. Together they confirmed
the following.

- System-browser opener → temporary loopback callback → signed-in dashboard. The
  WebdriverIO build uses a separate broker client process in place of the
  default-browser launcher; the Linux smoke goes through the opener.
- The Board and its claims rendered in the window. No request carried a cookie.
- On macOS only: an HTTP remote origin was rejected, and a message written in the
  window reached the Conversation.
- Switching connections asked the second server for its own login and sent
  nothing more to the first one.
- Loopback HTTP credentials stayed in memory: neither a refresh nor a revocation
  was sent, and each restarted process asked for an interactive login again.
- Logout of the current device remained in effect after a restart.
- Remote WebView navigation was denied and generic opener IPC was rejected.
- On macOS only: the window may set the count of waiting items, and calling the
  notification plugin directly was rejected.

The runs write their evidence to the ignored `desktop/artifacts/` directory:
`native-results.json`, `linux-webkitgtk-board.png`, `driver.log` and
`wdio/<platform>/`. The reproducible commands are in [README.md](README.md).

The following screenshot is retained from the Linux native run with synthetic
fixture data.

![Board of a shared Task in the Linux Tauri client](docs/linux-webkitgtk-board.png)

## Browser policy review fixes — 2026-10-03

The production consent page now permits only its validated callback origin and
port in `form-action`. Its document referrer policy retains Origin on the
same-origin consent POST while withholding referrers from the callback. HTTP
IPv6 literal connection profiles are rejected with supported alternatives, and
the invalid IPv6 CSP host-source has been removed.

Local regression results on macOS arm64 with Chromium 153.0.8010.12:

- The production Axum consent page was rendered and submitted in Chromium for
  two different ephemeral callback ports, then both PKCE exchanges succeeded.
  Another loopback port remained blocked, and callbacks received no referrer.
  Run `bash scripts/test-desktop-browser.sh`; the Desktop CI workflow runs this
  explicitly rather than relying on the Node broker acceptance fixture.
- All 8 desktop renderer/transport tests passed with the configured production
  CSP. Actual `/auth/config` requests succeeded through `127.0.0.1` and through
  `localhost` backed separately by IPv4 and IPv6-only listeners.
- All 17 native unit tests passed, including HTTP IPv6 rejection and guidance.
- Both desktop broker integration tests and all 4 existing OIDC integration
  tests passed against disposable PostgreSQL/NATS/Qdrant services.
- Backend/native Clippy passed with warnings denied. Rust formatting, ESLint,
  Prettier, shell syntax and whitespace checks passed for the changed sources.

These checks do not establish live Google login, a new packaged application run,
or hosted CI results for the review-fix commits.

## Not verified / release work

- The screens against a real server. Its Tenant API was still being built.
- A notification of the operating system on the screen. The native run set the
  count only; the browser suite checks when a notification is sent and its text.
- Signing in to Claude Code, Codex or Antigravity with a real account. The browser
  suite covers the relay and pasting the address against a native side in memory.
- Live Google login against the user's deployed OAuth configuration. The native
  tests use an external-browser broker fixture; real broker PKCE, consent,
  single-use exchange, refresh replay/recovery and revocation use backend tests.
- Persistent native credentials of an HTTPS connection. Both native suites use
  loopback HTTP, whose credentials are never stored.
- Local Windows runtime behavior, including Windows Credential Manager and
  WebView2; these require the hosted Windows job or a separate Windows run.
- Physical Linux desktop environments, a locked/unavailable OS store during
  sign-in, screen readers, and signed production installers.
- Release signing/notarization, installer distribution and automatic updating.

The built app is a development artifact. Sidecars, background services and bundled
PostgreSQL/NATS remain outside this client. The default desktop CSP blocks
external font stylesheets; installed fallback fonts are used in the native
screenshot. API data does not gain native permissions.
