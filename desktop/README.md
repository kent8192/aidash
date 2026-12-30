# Aidash Desktop

A Tauri 2 client for an **already running** Aidash server. It embeds the existing
`web/dist` React/Vite application; the API, agents and infrastructure stay on the
server. There is no sidecar, service installer, embedded database or native
business API.

## Run and build

Install the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/), the
repository's Rust toolchain and Node 24.12 or later. From the repository root:

```sh
npm ci --prefix web
npm ci --prefix desktop
npm run dev --prefix desktop
# A packaged application, containing the same production UI as the Web edition:
npm run build --prefix desktop
```

The Vite prebuild generates the HTTP client from the backend's OpenAPI contract.
The desktop Rust crate is a separate workspace so backend and worker builds do
not depend on GUI libraries. On macOS, `-- --bundles app` builds just the app
bundle. Signing/notarization and Windows signing credentials must be supplied
by the distributor; this repository does not contain them. An unsigned local
build is not a signed production release. Automatic updates are not installed.

Add a named connection using the server's configured dashboard `public_origin`, including
its port. Only origin URLs are accepted: no path, credentials, query or fragment.
Remote servers require HTTPS; HTTP is permitted for `localhost` and `127.0.0.1`.
Loopback HTTP connections are interactive-only: they keep the short-lived access
token in memory but never load, store or send a refresh credential. They therefore
require another browser sign-in after a connection change, token expiry or restart.
HTTP IPv6 literals such as `http://[::1]:8080` are rejected because WebView CSP
host-sources cannot allow them. For an IPv6-only local server, use
`http://localhost:<port>` or an HTTPS origin with a valid certificate; alternatively
configure the server to listen on `127.0.0.1`. The client validates TLS
certificates and rejects redirects on API/auth requests. Reverse proxies must
serve the API and `/auth` at that same origin.
Multiple HTTPS profiles retain separate logins; only one profile is active.

## Authentication and persistence

For a GCIP-backed server, configure `[dashboard.gcip]` as described in the root
README. The system browser chooses the organization and completes GCIP sign-in,
then returns to the existing consent page. The loopback PKCE handoff and native
client need no changes. Derived desktop sessions retain the browser's original
`auth_time`, so GCIP `validSince` can revoke both sessions together without
pausing admitted work. GCIP tokens never enter desktop credentials or storage.

GCIP second factors need no desktop code. The system browser loads the same
`/sign-in` page the web app uses, so an organization with an `enabled` or
`mandatory` MFA Requirement shows its TOTP challenge (or the enrollment step for
a user with no factor) there, before the page returns to the consent step. The desktop
process only receives the loopback code after the browser finishes, and it never
sees GCIP tokens or second-factor claims. Inside the desktop window the account
menu says "Two-step verification: set up in the browser" and shows the address of
the server and the steps to take there.

Configure the self-hosted backend's existing Google client, client secret and registered
`/auth/callback` URI as described in the root README. No new Google client secret
is distributed with the desktop client. Servers must advertise
`desktop_protocol: 2` at `/auth/config`; an older server produces upgrade guidance.

The native process binds a temporary random `127.0.0.1` port, prepares state and
S256 PKCE, and opens the selected server's sign-in page in the system browser.
The browser completes the existing Google flow and explicitly approves the
handoff. A single-use code (60 seconds) and state return to the loopback listener.
The code is bound to the initiating browser session, server origin, callback and
PKCE verifier. The desktop receives only Aidash credentials. The Google client secret remains on the server.
There is no embedded WebView login and no custom-protocol callback registration.

For HTTPS profiles, the native process stores the Aidash refresh credential in
macOS Keychain, Windows Credential Manager or Linux persistent Secret Service.
Namespaces include the application, development/production build, profile UUID
and normalized origin. Loopback HTTP profiles discard the refresh credential
returned by interactive sign-in and purge any entry retained by an older client
without reading it.
Linux needs an unlocked persistent Secret Service, such as GNOME Keyring; a
session-only kernel keyring and plaintext fallback are deliberately unsupported.
A locked/unavailable store reports an unlock/retry error and preserves its data.
Connection metadata alone is saved in the application configuration directory.

Short-lived access tokens cross the narrow native authentication interface and
exist only in memory. They are sent as explicit Bearer headers by `transport.ts`;
Web cookies are omitted. Refresh credentials never enter renderer storage, IPC
responses, logs, URLs or plaintext requests. Each HTTPS refresh records a proposed successor in the OS
store **before** sending it. Retrying the identical old/new pair recovers a lost
response. A used credential with a different successor, or reuse after its
successor has rotated, revokes the entire desktop session family. Requests are
serialized, and a single application instance owns the credential store.

Default backend policy, independent of Web session settings:

| Variable                          | Default   | Meaning                                |
| --------------------------------- | --------- | -------------------------------------- |
| `AIDASH_DESKTOP_ACCESS_SECONDS`   | `300`     | Access token lifetime (60–900 seconds) |
| `AIDASH_DESKTOP_IDLE_SECONDS`     | `2592000` | Session idle limit (30 days)           |
| `AIDASH_DESKTOP_ABSOLUTE_SECONDS` | `7776000` | Session absolute limit (90 days)       |

Idle and absolute limits accept 60–31536000 seconds, with idle <= absolute.
Only user activity extends the idle timestamp; background refresh and polling
do not. Absolute expiry requires another browser sign-in. Current-device
logout revokes that profile's session, while all-device logout revokes both Web
and desktop sessions for the identity. Removing a profile revokes its credential
first. Logout/removal requires the server and OS store to be available; failure
preserves the profile for retry. Google's account-level revocation limitations
are unchanged from the Web edition. A lost Workspace membership or a revoked
session takes effect at every protected HTTP boundary.
For a loopback HTTP profile, logout and removal clear local access without sending
a refresh credential; the client-discarded server-side refresh family expires under
the same idle and absolute limits.

## Servers, invitations and notifications

The account menu holds the servers: it connects to another saved one, connects to
the open one again, and opens the list that adds and removes them. Before sign-in
the same list is behind "Change". Looking at the list changes nothing.

The app has no address bar, so "Paste an invitation link" in the account menu
opens an invitation. A link of another server is named as such and not opened.

When the Inbox gains something, the app shows a notification of the operating
system with what it is and the title of its Task, and the app's icon carries the
number of waiting things where the desktop supports one. What already waited when
the app started is no news. The operating system decides whether notifications
appear. A refused one changes nothing else, and the Inbox shows the same things.
The page can only call the fixed `show_waiting` command. It has no permission for
the notification plugin itself.

Errors of the native side are English texts. The page translates them, and
`web/desktop-tests/errors.spec.mjs` fails when one has no translation.

## Sign-in to an External Agent

In a Personal Tenant a person can sign in to Claude Code, Codex or Antigravity with
their own subscription. The app opens the vendor's page in the system browser and
listens on the loopback port that the page returns to. It passes the callback
address to the server and keeps no token. When the port is taken, the browser does
not open or the command fails, the page shows the address to open and a field for
the address the browser ended on, as the web app does. A Shared Tenant offers no
such sign-in. Its Connections pay for Agents of every kind.

## Personal ChatGPT plan authorization

On a Self-hosted Deployment that opts into [Plan Connections](../docs/plan-connections.md),
the ChatGPT Plan of a Personal Tenant is connected through the system browser
and a separate temporary `127.0.0.1` listener. A Shared Tenant never uses a
Member's plan. The server holds the pending authorization, PKCE verifier
and nonce and alone exchanges the returned code. The Desktop client relays
only the callback URL over its authenticated Aidash session; it never receives
or stores Plan Tokens.

The listener validates OpenAI's authorization destination and the exact
loopback callback port/path before opening the browser. It accepts a callback
once. Switching the Aidash connection, opening another Tenant, logging out or
cancelling the flow releases it and prevents a late result from attaching
to a different person. Waiting for OpenAI does not block the native operation
mutex used by Aidash session refresh.

The existing Aidash sign-in handoff remains separate. Browser-only users can
paste their callback URL into the pending personal connection screen instead;
do not put callback URLs in chat or diagnostic logs. Real provider login/MFA
and consent require the owner and remain distinct from fixture-based native
tests.

## Boundaries

Web cookie/CSRF authentication remains intact. Desktop CORS permits exactly
`tauri://localhost`, `http://tauri.localhost` and the fixed development origin
`http://127.0.0.1:1420`, without credentialed cookies. Deployments do not need
wildcard origins. The shared transport cancels in-flight requests and checks the
connection generation through body consumption. The screens ask for news by
polling. Switching profiles ends the requests of the previous server and clears
the query cache, so that nothing asks that server again and none of its answers
appear under the next one.

Only the bundled main window can invoke the fixed application commands. There
are no generic HTTP, filesystem, shell, secret-read or opener IPC permissions.
Native HTTP operations target fixed `/auth` endpoints on the selected profile.
The external opener accepts the selected server's validated Aidash authorization
URL, the separately validated OpenAI authorization URL for an active personal
Plan Connection listener, or the validated page of an External Agent's vendor.
Remote navigation and new windows are denied. CSP forbids remote scripts,
frames and forms; remote API data receives no native capabilities.

## Verification

```sh
npm run build --prefix web
npm run test:unit --prefix web
npm run test:ui --prefix web
npm run test:desktop --prefix web
# Real Chromium submits the production consent page to the exact callback port:
bash scripts/test-desktop-browser.sh
RUSTC_WRAPPER= cargo test --manifest-path desktop/src-tauri/Cargo.toml --locked
# Uses the existing disposable Testcontainers PostgreSQL/NATS fixture:
RUSTC_WRAPPER= RUST_MIN_STACK=8388608 \
  cargo test --locked --test desktop_auth --test dashboard_oidc
# Real packaged Tauri + WebKitGTK + Secret Service, in a disposable Linux container:
bash desktop/tests/linux.sh
```

`web/desktop-tests` checks the configured desktop CSP with actual HTTP requests
through the shared transport for both accepted HTTP loopback hosts, as well as
CSRF, credential destinations, stale answers after a connection or session ends,
401 refresh and uncertain mutation outcomes. It also opens the dashboard with a
native side in memory (`web/tests/native-side.ts`): servers, invitations,
notifications and the sign-in to an External Agent. Two more tests compare the
command allowlists and the error translations with the Rust sources. The consent regression starts the production Axum router with a
disposable PostgreSQL/NATS fixture and an existing browser session. Real
Chromium renders and submits the consent page, follows its redirect to each of
two ephemeral callback ports, and confirms that other loopback ports are blocked.
The form policy permits only the current handoff's validated callback origin,
including its exact port, alongside `'self'`. Both browser regressions run in
the Desktop workflow. The consent document uses a `same-origin` referrer policy
so the form POST retains its Origin for CSRF validation; no referrer is sent to
the callback. The Linux native smoke uses actual IPC, HTTP, WebKitGTK, OS
secret-store cleanup and process restarts. It exercises browser handoff against a deterministic
broker fixture, not Google's live service. `desktop/artifacts/` contains its JSON
report and a screenshot of the Board. Both native suites open the shared Task that
the Web UI tests use: `desktop/tests/scene.mjs` takes it from the server in memory
of `web/tests/workspace-server.ts`.
The container disables WebKit's sandbox only for the root/Xvfb test environment;
the application does not disable it in production.

Manual release acceptance remains necessary for live Google login, locked-store
recovery, physical desktop Linux environments, signed installers, and each OS
not covered by a recorded native run. See `VALIDATION.md` for the actual local
results; CI definitions are not evidence that hosted checks have passed.

## Cross-platform native CI

The Desktop workflow runs the same WebdriverIO + `@wdio/tauri-service` acceptance
suite on standard `ubuntu-24.04`, `windows-2022` and `macos-15` runners. Linux and
macOS use the [embedded WebDriver provider](https://v2.tauri.app/develop/tests/webdriver/);
Windows uses the service's external `tauri-driver` provider with a matching Edge
WebDriver. All exercise real WebKitGTK, WebView2 or WKWebView, IPC, HTTP and the
interactive-only credential policy for loopback HTTP. No paid driver subscription is needed. The service can install
the Windows drivers automatically; CI installs a pinned `tauri-driver` first.

The Windows provider is a compatibility workaround: `tauri-plugin-wdio-webdriver`
1.4.0 uses WebView2 bindings 0.38 / windows-core 0.61, while this Tauri lockfile
uses WebView2 bindings 0.39 / windows-core 0.62. Their incompatible COM types
prevent the embedded plugin from compiling on Windows
([failure evidence](https://github.com/kent8192/aidash/actions/runs/37002409795/job/110824143894)).
Remove the target-specific dependency and provider selection once an embedded
driver release supports Tauri's current bindings and passes this same Windows
suite. Production Tauri dependencies remain unchanged.

```sh
npm ci --prefix web
npm run build --prefix web
npm ci --prefix desktop
npm run build:e2e --prefix desktop
npm run test:e2e --prefix desktop
```

The runner discovers Cargo's target directory, or accepts `AIDASH_E2E_BINARY`.
Linux requires a display and unlocked Secret Service. The CI helper
`desktop/tests/wdio/linux-session.sh` sets up a disposable store under
`RUNNER_TEMP` inside `dbus-run-session -- xvfb-run -a`; it must not be used to
unlock an existing personal store. macOS CI uses a disposable test keychain.
Local runs use the real OS store with a separate `dev.aidash.desktop.e2e`
credential namespace and random profile IDs, then remove their test credentials.

The tests cover startup, unsafe-origin rejection, fixture broker handoff, opening a
Workspace of a Shared Tenant and its Task, sending a message, every kind of entry on
the Board, the `show_waiting` command,
connection changes, cookie omission, denied navigation/opener IPC, and the absence of
refresh/revoke requests across profile changes and restarts. After a connection
change they check that the previous server receives no further request and that no
credential reaches a server that did not issue it. Three sequential WDIO launchers start distinct native
processes, verified by a fresh UUID for each launch, while retaining the same
profile metadata. PIDs are retained for cleanup and diagnostics because an OS
may reuse a PID after a process exits. Each phase
has a four-minute process timeout and no automatic test retries. Failure cleanup
stops the app and removes any legacy test credentials.
Screenshots and a JSON result are written to `desktop/artifacts/wdio/<platform>`.

Google and the OS default-browser launcher are outside this deterministic suite:
the `e2e` feature substitutes a separate Node broker client for the browser
launcher. The real PKCE exchange, temporary callback and credential adapter still
run. This is fixture authentication evidence, not live Google acceptance.

Both WDIO plugins are optional Cargo dependencies behind `e2e`. Normal builds
include neither plugin, global Tauri APIs nor WDIO permissions. The separate
`tauri.e2e.conf.json` enables those only for the instrumented debug build; a
compile-time error rejects `e2e` in release builds. Never distribute test binaries.

### Execution and storage limits

Standard hosted runner compute is free for this public repository under
[GitHub's current billing policy](https://docs.github.com/en/billing/concepts/product-billing/github-actions).
The workflow uses no larger runners and skips execution if the repository becomes
private. It runs on relevant pull-request changes or manual dispatch, without a
duplicate post-merge push run or schedule, and cancels superseded runs. Each
native job has a 30-minute timeout. Web assets are built once on Linux and shared
for one day; only small reports/screenshots/logs are retained for three days.
Native binaries and credential stores are never uploaded, and compiled Rust
targets are not cached. Only npm's download cache is reused. Artifact/cache
storage has its own account allowance; these limits are not an account spending
cap and do not change the account's billing settings.
