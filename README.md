# Aidash

Aidash 0.1 is a self-hosted platform for federated agents. Register an explicitly selected model and an agent, start a goal in the dashboard, and let agents claim work across Nodes, including Nodes of other independently operated Deployments. Workspaces retain tasks, artifacts, messages and an ordered event log. Workers persist their execution state and recover after process termination.

The current implementation includes Federation between Nodes, scoped remote Worker activation and Home commands, scoped authorization, policy-driven local agent generation, a recoverable cross-Node transaction protocol, persistent semantic memory, Creator and Trust workbenches, and Kubernetes deployment. See [architecture](docs/architecture.md), [authorization](docs/authorization.md), [generation](docs/generation.md), [distributed transactions](docs/transactions.md), [orchestration](docs/orchestration.md), and [protocol and recovery contracts](docs/protocol.md). Source and focused test coverage for these paths do not close the full scoped federation (#38), transaction (#40), A2A (#39), or combined release acceptance gates.

New multi-Node scoped transactions are temporarily rejected to prevent manifest disclosure after grant revocation. Previously admitted transactions continue durable recovery; see the [transaction contract](docs/transactions.md).

## Cargo workspace

Native server builds require the Protocol Buffers compiler (`protoc`) on `PATH`
for `reinhardt-grpc`. The provided Docker images install it in their build stage;
the standalone browser frontend builds do not require it.

All packages use Rust 2024. The virtual workspace defaults to `aidash-server`;
Reinhardt's `manage` CLI provides the standard management operations and Aidash's
registered custom commands, including `serve`, `server`, and `worker`:

```sh
cargo run --locked -p aidash-server --bin manage -- serve
cargo run --locked -p aidash-server --bin manage -- server
cargo run --locked -p aidash-server --bin manage -- worker
cargo run --locked -p aidash-server --bin manage -- --help
```

The `aidash` binary delegates to the same command registry and only preserves
the existing executable name and default `serve` behavior. Existing
`cargo run --locked -- serve`, `server`, and `worker` invocations remain valid.

An operator can start or check an assigned Task's Execution Pod with
`manage execution-pod ensure --space <space-uuid> --task <task-uuid>`.
The command checks the Deployment policy and reports readiness. To expand the
Task Layer's PVC, add `--layer-bytes <bytes>`. Expansion reserves the increase
against total Space capacity and requires an expandable Kubernetes StorageClass.
Tasks wait for capacity when their Pod cannot fit.

On Unix, `server` and `serve` can receive an owned listening socket through
`AIDASH_LISTEN_FD`, validated against `AIDASH_LISTEN`. The
[transaction process fixture](docs/operations/transaction-acceptance.md) uses
this handover to keep its endpoints reserved across process restarts.

| Package               | Responsibility                                                           |
| --------------------- | ------------------------------------------------------------------------ |
| `aidash-domain`       | Business models, typed state, and pure invariants.                       |
| `aidash-application`  | Authorized use cases, shared execution contracts, and external ports.    |
| `aidash-harness`      | Agent steps, worker activation, leases, cancellation, and recovery.      |
| `aidash-runtime`      | Background supervision, shutdown, and worker drain.                      |
| `aidash-integrations` | Inference, HTTP/MCP, NATS and Kubernetes adapters.                       |
| `aidash-server`       | Reinhardt HTTP/ORM/settings, app repositories/migrations, and bootstrap. |

`server/src/bootstrap.rs` assembles the concrete adapters for both HTTP and
workers. Apps are ordinary Rust modules. The harness depends on application/domain
contracts; application/domain do not depend on the harness. Domain/application/harness
production dependency closures exclude runtime, integrations, the server, Reinhardt,
Axum, SQLx, SeaORM, and reqwest; CI checks these boundaries against locked Cargo metadata.

### Community and Enterprise builds

The packages above form the **Community build**, which runs only the
`self-hosted` Offering. `enterprise/` is a separate Cargo workspace with its own
`Cargo.lock`. It composes `aidash-server` into the **Enterprise build**, which
runs only the `cloud` and `dedicated` Offerings. Each Deployment selects its
Offering in `[deployment] offering` of its settings, and `self-hosted` is the
default. A build refuses to start with an Offering it does not run.

```sh
cargo test --locked --manifest-path enterprise/Cargo.toml
cargo run --locked --manifest-path enterprise/Cargo.toml --bin aidash -- serve
```

The Enterprise server needs `offering = "cloud"` in `server/settings/local.toml`.
See [Community and Enterprise builds](docs/operations/community-and-enterprise-builds.md)
for the layout, the alignment and export checks, and the images.
The React dashboard remains in
`web/` and uses the existing URL, JSON, authentication, and SSE contracts.

Reinhardt's exact revision is pinned in the [workspace manifest](Cargo.toml),
aligned with Enterprise and the infrastructure observer, and retained in their lockfiles. The initial
project and app scaffolds were generated with the Reinhardt CLI. Server tests use
its composable guard, method-aware stub router, configurable PostgreSQL fixture,
and request builder with per-request headers and redirect policy. The PostgreSQL
17 extension image remains project-specific. Shared JetStream setup uses the native
Send fixture after reinhardt-web#6705 fixes #6702. Native ORM timestamp bindings
include the #6703 repair from #6704; both issues remain open until closed by the
maintainer because their fixes merged into the development branch. Streaming
clients retain no total timeout while reinhardt-web#6689 remains open.

### Standalone authentication and Marketplace

The Enterprise workspace also contains two independent services:
[shared authentication](enterprise/auth/README.md) and
[Marketplace distribution](enterprise/marketplace/README.md).
Each has its own process, configuration, schema, database role and migration
command. They start without the Cloud server, worker or NATS. A physical
PostgreSQL instance may be shared with separate ownership and credentials.

Each product is one Reinhardt Pages project whose browser calls typed
`server_fn` functions in its own native service. Each image bundles that
product's WASM assets and executable. See the [independent deployment chart](enterprise/deploy/standalone-service/README.md)
and [approved authentication/distribution design](docs/authentication-and-standalone-marketplace-design.md).
The [standalone Compose profiles](enterprise/deploy/local/README.md) start either
product with `cargo make auth-dev` or `cargo make marketplace-dev`; root
`compose.yaml` remains the Cloud development stack.
Cloud enables shared authentication explicitly through `[dashboard.common_auth]` and
`[dashboard.oidc]`; direct `[dashboard.gcip]` sign-in is mutually exclusive.
Dedicated and Self-hosted keep independent sign-in. Import retained legacy
Identity UUIDs before the Cloud cutover; Marketplace sign-in creates no Cloud Tenant.

## Run locally

### One-command Kubernetes start

With Docker, kind, kubectl, Helm, curl, Python 3, and cargo-make installed, run:

```sh
cargo make k8s-up
```

This creates a dedicated `aidash-local` kind cluster, builds and imports the
Aidash backend, frontend, and PostgreSQL images (`vector` and `pg_trgm`),
starts PostgreSQL 17 and JetStream NATS, deploys the server,
worker, and frontend with Helm, and exposes the dashboard at
<http://127.0.0.1:8080>. The frontend Service serves the dashboard and proxies
API, authentication, federation, and health requests to the internal backend Service.

The server and worker use a PostgreSQL [Secret Store](docs/provider-credentials.md).
Startup generates its Master Key and fingerprint key once in the `aidash-local-app`
Secret, so Tenants can connect OpenRouter under **Provider connections** without
manual Store setup. Re-running `k8s-up` preserves both keys; `k8s-down` deletes
them together with the local database. Partial or invalid keys stop startup
instead of replacing keys that may protect existing credentials.

Before starting the application, a one-shot Job provisions the Node's JetStream
activation stream and durable worker consumer. Re-running `k8s-up` safely
reuses them; a failed provisioning Job stops startup.

The built-in loopback endpoint is plain HTTP, so it does not support browser sign-in. The dashboard shows setup guidance. It carries no Tenant content or settings authority: issue a Tenant's first Subject Credential from the host with `manage issue-subject-credential --tenant <tenant> --subject <subject>` once its policy defines the subject ([authorization](docs/authorization.md)). Browser sessions require a trusted HTTPS dashboard origin. To enable OIDC, publish the frontend Service and its API/auth proxy through HTTPS, add `AIDASH_OIDC_CLIENT_ID`, `AIDASH_OIDC_CLIENT_SECRET`, and that HTTPS `AIDASH_OIDC_PUBLIC_ORIGIN` to the `aidash-local-app` Secret, then re-run `cargo make k8s-up` to restart the Pods. Register the matching `https://<dashboard-origin>/auth/callback` URI in Google Auth Platform. Google endpoints must be reachable from the backend Pod. Add provider credentials to this Secret as needed:

```sh
kubectl --kubeconfig private/local-k8s/kubeconfig -n aidash-local edit secret aidash-local-app
```

The task keeps a dedicated kubeconfig in `private/local-k8s/` and does not
change the current kubectl context. The local host port is fixed at `8080` in
`deploy/local-k8s/kind.yaml`.

`cargo make k8s-status` shows Pods and Services. `cargo make k8s-down` removes
the dedicated cluster and its persistent local data. Re-running `k8s-up` updates
the images and Helm release while keeping the existing cluster data. Startup
reapplies the example credentials from `deploy/local-k8s/secrets.yaml`; extra
provider keys added to the app Secret are retained.

If a cluster created with the previous Python helper uses a different port or
PostgreSQL password, recreate it with `cargo make k8s-down` followed by
`cargo make k8s-up`. This deletes its local database and other persistent data.
Recreate it the same way if its database predates the `aidash_owner` and
`aidash_server` roles (see [Database roles](#database-roles)).

### Docker Compose development

Prerequisites: `cargo-make` and Docker Compose v2.24 or later. Rust 1.96
and Node.js 24.12.0 run inside the development images. Start PostgreSQL, NATS,
the backend and Vite in detached mode:

```sh
cargo make dev
```

Open <http://127.0.0.1:5173> and configure Google OAuth as described below to sign in.
The backend defaults to <http://127.0.0.1:18080>. Compose reads `.env`
directly; set `AIDASH_BACKEND_PORT` or `AIDASH_FRONTEND_PORT` there to change
host ports. Run `docker compose --profile dev logs -f` to follow logs and
`cargo make dev-down` to stop the services while retaining their data volumes.
Re-run `cargo make dev` to rebuild after source changes. The example credentials
and localhost bindings are for local development. Configure unique credentials
and an HTTPS endpoint for a deployed Deployment.

The `aidash` and `manage` binaries give Tokio worker threads an 8 MiB stack
in release builds. A claimed or delegated Run can overflow Tokio's 2 MiB
default. Debug builds, including the Compose development backend, use 16 MiB
for workers and the startup thread to accommodate unoptimized frames
([#597](https://github.com/kent8192/aidash/issues/597)).
Set `RUST_MIN_STACK` in bytes to override these defaults. For example,
`RUST_MIN_STACK=8388608` selects an 8 MiB stack in either build.

Compose waits for JetStream readiness and provisions the activation stream and
durable consumer before starting the backend. The stream is recreated after
`docker compose --profile dev down -v`, so a fresh stack exercises broker
activation instead of relying on database recovery alone.

The backend starts with a PostgreSQL [Secret Store](docs/provider-credentials.md),
so a Tenant can connect OpenRouter under **Provider connections**. Compose
generates the Store's Master Key and fingerprint key once, in the
`provider-credentials` volume. `docker compose --profile dev down -v` deletes
them together with the database that holds the encrypted credentials.

The Compose backend admits core work through a [capability execution profile](docs/operations/core-capabilities.md)
with the default limits, so Goals for Agents with core capabilities run instead
of failing with `CAPABILITIES_DISABLED`. Working files live in the
`capabilities` volume. The stack has no isolated Runner, so Sandboxed tools
such as shell and Python stay unavailable.

The Compose backend also turns on Personal Tenants (`[tenancy] personal_tenants = true`,
mounted as its `local.toml`), so your first Google sign-in gets a Personal
Tenant without approval. Other Self-hosted deployments keep the Offering's default, `false`
(see [Tenancy Rules](docs/authorization.md#tenancy-rules-tenant-creation-and-invitations)).

To sign in without a Google client, first expose the frontend and its API/auth
proxy at a trusted HTTPS origin and set that origin in `.env`, together with
this Compose override:

```dotenv
COMPOSE_FILE=compose.yaml:deploy/local-oidc/compose.yaml
AIDASH_OIDC_PUBLIC_ORIGIN=https://dashboard.example.test
```

Run `cargo make dev` to start a generic local OIDC issuer and its loopback relay
with the development stack, and to point the backend at it. The HTTPS proxy must
route the dashboard, `/api`, and `/auth` to the Compose frontend without changing
the configured public origin. The issuer signs in whatever subject you type on
its page, so it is for local development only. The relay makes
`http://127.0.0.1:18099` reachable inside the backend's network namespace, so
the browser and backend use the same issuer. Both use the official Node.js image
independently of the frontend build, including on the first start or with a
custom `COMPOSE_PROJECT_NAME`.

Demo data (fictional Tenants, subjects, Registry entries and Catalog Approvals) loads by hand into the running backend. Each Demo Tenant receives a default Node, where its Catalog Approvals apply. The command refuses unless `[demo_data] enabled` is set, which the Compose `local-settings` config does:

```sh
docker compose --profile dev exec backend aidash demo-data \
  --from /app/deploy/demo-data/structure.json \
  --people /app/deploy/demo-data/local-people.json
```

Each input digest loads once; a rerun with unchanged inputs prints `Demo data unchanged`. The local people file reserves `alex@example.test` for the `acme` administrator and `globex` member Demo Tenants, and `taylor@example.test` for a member of `acme`. Sign in with the local issuer above as subject `alex` to land in them. Demo data holds no Provider Credentials, so a Demo agent runs only after a Tenant Administrator connects OpenRouter with **Connect OpenRouter** and binds the resulting Provider Credential. Environments (develop, `pr-N` and test) load Demo data automatically; see [enterprise/infra/gcp/README.md](enterprise/infra/gcp/README.md).

For a production Self-hosted Deployment, configure dashboard sign-in and run
`aidash bootstrap --email admin@example.com` on the host after migrations. The
command creates or reuses the Tenant labelled `default`; use `--tenant` to
select a generated Tenant name or another label. Sign in at the dashboard with
the verified address to receive separate Tenant Administrator and Deployment
Administrator grants. The command prints the generated Tenant name and may be
run again for recovery. Host Access is required.

The [authorization API](docs/authorization.md) issues revocable subject tokens for tenant-scoped workspaces, approved Registry discovery, local agent execution and event streams. Workers recheck the root and delegated agents at every durable boundary. Where the Tenancy Rules turn Personal Tenants on, Google sign-in creates personal Tenant authority; otherwise a new identity files a registration request. Shared Tenant membership requires approval and Deployment Administrator access requires a separate explicit grant. Its selected authority is local to each tab. Existing API Bearer credentials remain available. Deployment Administrators use **Access policies / アクセス制御** to edit role/attribute policies, simulate decisions, approve registration requests, manage mappings and Deployment Administrator grants, and issue or revoke subject credentials. Scoped remote federation remains under implementation.

### Aidash Cloud GCIP sign-in

Cloud and Dedicated deployments can select GCIP as the sole dashboard issuer. GCIP sign-in is part of the Enterprise build, which reads `[dashboard.gcip]`; the Community build does not know the section. `[dashboard.gcip]` and `[dashboard.oidc]` are mutually exclusive. Self-hosted OIDC stays optional and unchanged. Add this section to the selected server settings file:

```toml
[dashboard.gcip]
project_id = "aidash-cloud-project"
web_api_key = "PUBLIC_FIREBASE_WEB_API_KEY"
public_origin = "https://develop.aidash.run"
auth_helper = "public_origin"  # default "firebase"
session_absolute_seconds = 2592000
session_idle_seconds = 604800
shared_pool = "shared-pool-id"
password_sign_up = ["shared-pool-id", "acme-pool-id"]

[dashboard.gcip.tenant_bindings]
acme-pool-id = "acme"

[dashboard.gcip.providers]
shared-pool-id = ["google.com", "password"]
acme-pool-id = ["oidc.acme"]

[dashboard.gcip.sign_in_domains]
"acme.example" = "acme-pool-id"
```

`shared_pool` names at most one Shared Pool: a GCIP Tenant with no Tenant Binding, whose identities follow the Tenancy Rules. Tenant Bindings are optional and map a GCIP Tenant one-to-one to an Aidash Tenant name, for a Tenant that brings its own single sign-on. Startup refuses a Shared Pool that is also bound, and a Binding that names a Tenant without a root record or a Personal Tenant. A GCIP Tenant that is neither shared nor bound admits nobody, and its identities are disabled. An identity whose GCIP Tenant changes between shared and bound is disabled until a Deployment Administrator restores it. Sign-in through the pool of a deleted bound Tenant is refused with `410 tenant_deleted`. Terraform supplies these IDs, provider choices, signup settings and Sign-in Domains to the environment runtime secret. The runtime uses Application Default Credentials for tenant-scoped `accounts:lookup`; it never uses the public web API key as an administrative credential. See [GCIP infrastructure setup](enterprise/infra/gcp/README.md#gcip-sign-in) and [authorization](docs/authorization.md#gcip-sign-in).

The lazy `/sign-in` page asks for an email first. A form `POST /auth/login` routes a Sign-in Domain (a verified email domain, lowercase ASCII with punycode for IDN) to its bound GCIP Tenant, and every other address to the Shared Pool. Either creates a browser-bound ten-minute transaction. Without a Shared Pool, unknown domains and malformed addresses receive one identical response. Sign-in Domains only route; they never grant authority. The npm Firebase Auth SDK uses memory persistence, popup federation and an email/password form; signup waits for verified email. When the browser blocks the popup, federation falls back to a redirect that returns to the same transaction. The backend verifies signed ID tokens and live Account Status, then exchanges them for the existing opaque HttpOnly Aidash session. GCIP tokens are discarded and are never put in browser storage; every attempt also removes any `firebase:` storage keys and Firebase's IndexedDB store. A Tenant whose MFA Requirement is `enabled` or `mandatory` ([tenant MFA](enterprise/infra/gcp/README.md#tenant-mfa)) makes the same page ask for the 6-digit code of the user's authenticator app after the first factor, for popup, password and redirect sign-in alike. A user with no factor on a `mandatory` Tenant is led through TOTP enrollment (setup key and `otpauth://` link) before the exchange, and the account menu offers the same enrollment as "Set up two-step verification" by signing in again through the session's own GCIP Tenant (`GET /auth/login` with a valid session), because Aidash keeps no GCIP user between attempts; a user who already holds a factor answers its challenge first and then adds the new authenticator. GCIP enforces the Requirement; the exchange verifies the token exactly as before and never reads second-factor claims as authority. Registration approval, Mappings and Deployment Administrator grants remain Aidash authority.

`auth_helper` selects the origin that serves Firebase's sign-in helper. The default, `firebase`, uses `<project_id>.firebaseapp.com` and needs no proxy, but provider consent screens show that domain and redirect sign-in fails in browsers that block third-party storage. `public_origin` uses the `public_origin` host as `authDomain`. Choose it only after the public origin transparently proxies `/__/auth/*` and `/__/firebase/init.json` to `https://<project_id>.firebaseapp.com` without forwarding Aidash cookies, for example with nginx:

```nginx
location ~ ^/__/(auth/|firebase/init\.json$) {
  proxy_pass https://<project_id>.firebaseapp.com;
  proxy_ssl_server_name on;
  proxy_set_header Host <project_id>.firebaseapp.com;
  proxy_set_header Cookie "";
  proxy_set_header Authorization "";
  proxy_hide_header Set-Cookie;
}
```

Then register `https://<public origin host>/__/auth/handler` as each identity provider's redirect URI (the SAML ACS URL for SAML providers). Aidash Cloud environments switch to `public_origin`, and their SAML ACS URL, with the deployment that installs the Caddy proxy.

### Dashboard OIDC setup

Self-hosted Aidash signs in through any OpenID Connect issuer, directly with Google by default, using Authorization Code with PKCE. The backend verifies the ID token's signature, issuer, audience, expiry and nonce before creating an HttpOnly session; it never exposes the issuer's tokens or the client secret to the browser. Identity is keyed by issuer and `sub`, never by email. The steps below use Google; for another issuer, set `AIDASH_OIDC_ISSUER` to its issuer URL and register the same redirect URI with it.

1. In [Google Auth Platform](https://console.cloud.google.com/auth/overview), configure your application's branding and audience. Add permitted test users while the app is in testing.
2. Create an OAuth client of type **Web application**. Register the exact authorized redirect URI `<origin>/auth/callback`, for example `https://dashboard.example.test/auth/callback`.
3. Set `AIDASH_OIDC_CLIENT_ID`, `AIDASH_OIDC_CLIENT_SECRET`, and `AIDASH_OIDC_PUBLIC_ORIGIN` on the backend as shown in `.env.example`, then restart it. `AIDASH_OIDC_ISSUER` defaults to `https://accounts.google.com`. Keep the client secret on the backend only.

The Vite proxy forwards `/auth` to the backend. Every dashboard origin that enables browser sign-in must use trusted HTTPS, which enables Secure host-only session cookies. Upgrading from a release that allowed loopback HTTP signs existing browser sessions out once; desktop credentials are unaffected. Sessions expire after 30 days or 7 days without user activity by default. See [Google's OpenID Connect documentation](https://developers.google.com/identity/openid-connect/openid-connect) for provider setup.

Aidash reads no account status from an OIDC issuer: a valid ID token is the whole admission. An issuer may still send back-channel logout notifications to `POST /auth/backchannel-logout`; Google sends none. Account changes at the issuer therefore do not immediately revoke existing Aidash sessions or pause admitted work. Aidash continues checking local identity disablement, subject policy, mappings and credentials at execution boundaries; use local mapping/deployment-administrator-grant revocation to remove access. Aidash logout affects Aidash sessions, not the Google browser session. No offline Google access or refresh token is requested.

Switching issuers creates separate external identities: mappings and Deployment Administrator grants of the old issuer are not transferred to the new one, even if email addresses match.

Changing issuers requires a coordinated stop/start, including when switching back. Stop every Aidash server and worker that shares the database, update all replicas to the same issuer configuration, and then restart them before allowing sign-in. Do not use a rolling restart: a process still using the old issuer can permanently disable identities and revoke sessions created under the new issuer. See the [issuer-switch procedure](docs/authorization.md#switching-issuers) before migrating.

When `[tenancy] personal_tenants` is `true`, a verified Google sign-in provisions one personal Tenant and user subject for that external identity. With `false`, the Self-hosted Offering's default, a new identity instead files a registration request for a Deployment Administrator to approve. With a personal Tenant, personal use requires no registration request: the dashboard selects the personal Mapping when no valid authority is saved for the tab. The allocation is tied to the verified provider identity, not its email or display name, and later sign-ins reuse it. Existing shared Tenant Mappings and explicitly granted Deployment Administrator access remain separate choices.

Google users with a personal Tenant can join a shared Tenant by choosing **Request access to shared tenant** in **Account settings**. A Deployment Administrator approves the authenticated request against an existing enabled user subject in **Access policies**; a pending request does not interrupt personal use. Shared approval never grants Deployment Administrator access. Use the Host Access `manage bootstrap --email <email> --tenant <tenant>` step to reserve the first Deployment Administrator on a Self-hosted Deployment. After the person signs in, use their External Identity UUID with `manage issue-deployment-administrator-token --identity <UUID>` from the host. The command prints the token once as JSON and the token expires after one hour. `--expires-in-seconds` can shorten that lifetime. Set `core.secret_key` or `REINHARDT_SECRET_KEY` to the Deployment's framework key. GCIP sign-in retains its enrollment and approval flows, and Aidash checks its Account Status at most 15 minutes after the last successful check; a definite disablement revokes browser sessions and pauses work. Once the account is enabled again, a Deployment Administrator must explicitly call `POST /api/dashboard/identities/{id}/restore`; previously revoked sessions require a new sign-in. Current-browser and all-device Aidash logout are separate dashboard actions.

Every Tenant has its own Registry, which only its subjects reach. The **Registry** screen can register models, tools, skills, clusters, agents, approval Deciders and embedding providers for a subject with `registry.create`, and a subject with `catalog.approve` approves each version before use; approving an agent also makes it runnable. Register a model before an agent. Inference uses OpenRouter `/chat/completions` by default. An OpenRouter Provider Credential model may declare `wire_api: "responses"` to use `/responses`, in streaming or non-streaming mode. Omitting `wire_api` or choosing `"chat"` preserves the existing request shape. Plan Connection and Keyless definitions must omit the field. The Responses adapter currently accepts text and verified images, with automatic caching; definitions advertising audio input or explicit cache breakpoints are rejected. Specify the provider's actual model ID, context window, modalities and cost metadata. Model and embedding configurations never reference an environment key (ADR 0006): they either name the Provider Catalog entry `provider_credential: "openrouter"`, which uses the Tenant's connected OpenRouter Provider Credential, or call their endpoint without a key and name `provider: "openai_compatible"`. Aidash calls such a Keyless endpoint as an OpenAI-compatible API and sends it nothing that only OpenRouter understands. It may connect only to public addresses unless the Deployment permits its exact origin in `[keyless_endpoints] permitted_private_origins` or `AIDASH_KEYLESS_PRIVATE_ORIGINS` (see [Keyless endpoints](docs/provider-credentials.md#keyless-endpoints)). `AIDASH_SECRET_*` references remain in Deployment settings for declared Research providers and runners. Tenant tools and sandboxed code use [Tenant Secrets and External services](docs/tenant-secrets.md). File previews, Retained versions and message citations are described in [File previews and Retained versions](docs/file-previews-and-retained-versions.md). With a configured write-only Secret Store, Tenant settings can inspect metadata, revoke, bind, unbind and delete [Provider Credentials](docs/provider-credentials.md). Key Material is obtained through Provider Authorization: **Provider connections** in Tenant settings runs OpenRouter's OAuth PKCE flow on the server (Connect, Reconnect) and never shows the key. A Self-hosted Deployment also accepts a pasted key (**Paste a key**) or one stored from the host with `manage store-provider-credential` ([Supplied keys on Self-hosted](docs/provider-credentials.md#supplied-keys-on-self-hosted)). Registry configs use the closed Catalog ID `provider_credential: "openrouter"`. Admitted Runs pin a Tenant-owned Provider Credential ID. With a self-hosted PostgreSQL Store, Tenant provider calls read that Credential's pinned version locally after metadata validation. With a Cloud Secret Manager Store, Tenant provider calls fail closed after metadata validation until the credential broker from Issue #137 is configured. Model selection is explicit; Aidash does not select fallback models or automatically route between models.

Cloud environment retirement deletes its dynamic BYOK secrets before removing the data disk and runtime identity. Human-run bootstrap grants deploy only prefix deletion and project inventory for this cleanup, preserving the Create/Manage-only IAM grant boundary. Deploy remains the trust root under #151 because it already controls the delete-bearing Manage binding; project inventory makes secret names visible to it. See the [infrastructure trust boundary](enterprise/infra/gcp/README.md).

Registration starts with an editable English `adjective-animal` name and one description field. The server assigns a UUID v7 internally; the registration form does not expose an ID field. The form retains a private request key for unchanged retries, and the server saves its assigned ID atomically with registration. API clients can still supply explicit IDs or send an `Idempotency-Key` UUID header; reusing a key with different input returns a conflict. An ID and version together identify the immutable registration. The form stores name and description in `en` and provides editable discovery languages defaulting to `ja`/`en`. Skills can import existing `SKILL.md` instruction files. Agent creation prioritizes selected Skills, optional additional instructions, and personal PDF/Excel/text references; see [Skills-first agents](docs/features/skills-first-agents.md) for supported formats and execution limits. Clusters select an exact coordinator-agent version, and tools have connection-specific fields plus an argument editor for text, numbers, booleans, groups and lists. Argument editors preserve allowed values, patterns and numeric bounds. Native web tools provide the URL argument automatically. Agent tools use fixed task arguments: required title and description, with optional requirements, dependencies and parent task. No configuration JSON is entered. Authenticated HTTP/MCP tools name an optional Tenant Secret with a recorded destination host; OpenRouter embeddings use the Tenant's OpenRouter Provider Credential, OpenAI-compatible embeddings are called without a key (a private embedding server needs its origin permitted). A subject needs `secret.use` to name a Tenant Secret and `secret.manage` to change its value or permitted hosts.

Embedding registration and new semantic indexes default to OpenRouter `https://openrouter.ai/api/v1`, model `google/gemini-embedding-2`, model version `1.0.0`, **3072 dimensions**, and accepted inputs `text` and `image`. Registrations that omit inputs accept text only. The adapter sends the approved `dimensions`, float encoding, and the current Tenant data policy (ZDR by default) to `/embeddings`, and validates the returned model and vector dimensions before accepting the result. Smaller dimensions can reduce database storage and similarity-computation cost, but may reduce retrieval quality and do not reduce API input charges. Workspace index generations and pinned bank policies must use the same embedding configuration. Index updates validate every pinned bank, including empty banks, and bank policy changes validate the existing index. Pinned banks also require the index to stay enabled. Compatible settings updates can rebuild a generation. To adopt a different embedding, register and approve its definitions and configure a fresh Workspace index before creating its banks; existing banks retain their pinned embedding until an atomic migration is supported. Model version is an embedding generation label set by whoever configures the index (a subject holding `semantic.index.manage`, which `members` hold, or a Deployment Administrator); change it when the upstream model contract changes. Native memory remains text-only. Node Drive files published with indexing are split into passages and embedded with the Tenant's active embedding setting, including supported images when that embedding accepts image input; `drive_search` finds them, and opening a match reads that Drive version ([ADR 0160](docs/adr/0160-deliverables-live-in-node-drives.md)). Reference Document images use a separate Agent-version-private collection and its pinned embedding; Workspace and reference scores are not merged. Image Thread Attachments enter the same index when they are posted, under the poster's authority; each may carry an Image Description (required when an Agent posts the image) that is embedded with it, so its words also find the image. An attachment match names the message and attachment with the message text and description, never the image; a Run may use an attachment as an image query only after it selected that attachment for its own inference, and a text-only model opening a matched image receives its description instead. See [OpenRouter embeddings](https://openrouter.ai/docs/api_reference/embeddings).

For **OpenRouter**, connect the Tenant under Settings → Provider credentials → Provider connections and bind the resulting Provider Credential. The Registry model form uses OpenRouter: search the live model catalog by name or ID and select a text model with tool calling. Aidash fills the model ID, endpoint, context window, maximum output tokens and indicative per-million-token pricing automatically. Models without a published maximum output limit are not offered. Any signed-in member reads the catalog through `GET /api/providers/openrouter/models`, which answers `{models, stale, fetched_at}`. The server fetches it at most once every ten minutes for everyone; while OpenRouter fails it serves the last catalog, marked `stale`, for up to a day, and otherwise answers 502. Catalog failures can be retried from the form. No credential reference is entered in the model form; models register with `provider_credential: "openrouter"`.

The Registry stores the catalog's advertised output maximum as model metadata. Keyless definitions may omit it. Ordinary inference leaves output allocation to the provider. MCP Sampling and protocol probes send their explicit limits. OpenRouter requests use Bearer authentication. A Tenant's Data Protection Level governs only what Aidash asks of OpenRouter: No Restriction asks nothing, No Training (the level new Tenants start at) sends `provider.data_collection = "deny"`, Safety Retention sends `provider.zdr = true` pinned with `provider.only` to routes on OpenRouter's current ZDR list, and Zero Data Retention does the same but excludes every route the list marks `safety_retention`, matching each `(model_id, tag)` pair and dropping parent tags. The ZDR list is cached for 30 seconds; when it is unavailable, a call that needs it is refused rather than sent with `zdr: true` alone, and a model with only Safety Retention routes is refused at Zero Data Retention. The Enterprise broker checks `provider.only` against the same list. A Deployment can set `deployment.data_protection_floor`, and a delegation chain is held to the strictest level of any Tenant in it; a Tenant on another Deployment counts as Zero Data Retention with both switches on until cross-Deployment policy exchange exists. Provider tools run only at No Restriction. Plan Connections (ChatGPT subscriptions) and Tenant Keyless endpoints are outside the level: each has a Tenant switch that forbids it, off by default, which applies when any Tenant in the chain turns it on; Deployment-hosted models are never forbidden. Every Run a Plan Connection carries records it in its event history. Research, page reading, Tenant HTTP/MCP tools and Agent Plugin remote MCP servers are outside this policy. OpenRouter screens all traffic, zero data retention included, for child sexual abuse material and may keep flagged content for review and legal preservation; no level avoids that. Tenants remain responsible for OpenRouter account settings, including Input & Output Logging. The model picker offers only the reasoning effort levels advertised by the catalog, excluding `none` for models with mandatory reasoning. Leaving effort at the model default omits the override. Selected values are saved with the model and sent as `reasoning.effort`; `provider.require_parameters = true` prevents routing to endpoints that ignore requested parameters. See [OpenRouter ZDR](https://openrouter.ai/docs/guides/features/zdr) and [reasoning options](https://openrouter.ai/docs/guides/best-practices/reasoning-tokens). History compaction uses Jev separately, as described below. Local tests use protocol fixtures and do not make paid OpenRouter calls.

Run-linked provider calls with a recorded remote admission or remote task origin are currently refused because Federation does not publish the source Tenant's current Data Protection setting. Local ancestry is checked on each send. A remote policy exchange, including provenance for maintenance over remote content, is required for full chain-wide support.

Model registration uses an editable `modelprovider-modelname-reasoningeffort` name instead of the general entity default. For example, selecting `anthropic/claude-sonnet` with `high` suggests `anthropic-claude-sonnet-high`. Names follow model and effort changes until manually edited. The suffix uses the catalog's default effort when known, `default` when unspecified, and `none` for models without reasoning support.

Prompt caching is on by default. Registration writes `cache_mode: explicit` on a new model on a supported OpenRouter route (`anthropic/`, `openai/gpt-5.6`, `openai/gpt-6`), and every Agent that does not say `prompt_cache: off` sends cache breakpoints when its Run uses such a model, whether the Agent names the model or a person chooses it for the Task. Other routes, such as Gemini and DeepSeek, cache on their own and receive no markers. Every step of an Ordered or Native Run sends an opaque `session_id`, so the Run stays on one provider. Turn the breakpoints off with `prompt_cache: off` on the Agent or `cache_mode: none` on the model, for example for an Agent that makes one model call per Run. `prompt_cache: off` does not stop a provider's own automatic caching. See [Context Projection Versions](docs/features/context-projection.md#prompt-caching).

Self-hosted Deployments with the encrypted PostgreSQL Store offer personal [ChatGPT Plan Connections](docs/plan-connections.md) by default. An operator can forbid plan usage for every Tenant with `[deployment] forbid_plan_connections = true`. A subject connects their own plan from personal settings, then registers a model with `plan_connection: "chatgpt"`. Its Runs use the Responses API and never fall back to a Tenant's OpenRouter credential. Legacy, Ordered and Native projection are supported without retaining provider reasoning. Cloud and Dedicated plan usage remains disabled pending the hosted-app approval tracked in #248.

### Migrating existing model registrations

Direct OpenAI Platform API-key and Anthropic inference configurations are no longer supported. Register a new OpenRouter model version using the catalog, then register agent versions referencing that model. Personal ChatGPT Plan Connections use their separate authorization and model source described above. OpenRouter calls follow the current Tenant Data Protection requirement. Omitting `reasoning_effort` preserves the model default; calls requiring ZDR never fall back to non-ZDR routes.

**Upgrading past #158 (breaking):** `credential_env` and `AIDASH_SECRET_OPENROUTER` / `AIDASH_SECRET_EMBEDDING` no longer configure model or embedding providers. Registry model and embedding entries, their installation overrides, and semantic index specs that contain `credential_env` no longer load, and the `registry/0024_model_provider_keys` and `knowledge/0031_embedding_provider_keys` migrations refuse to run while such records exist. Delete those entries or remove the key from those overrides (or reset the development database), connect OpenRouter for each Tenant through Provider connections, then register new versions with `provider_credential: "openrouter"` (or without a key for an unauthenticated endpoint). Jev moved to OpenRouter as well: `AIDASH_SECRET_JEV`, `AIDASH_JEV_ENDPOINT` and `AIDASH_JEV_MODEL` are ignored, `compactor` entries drop `provider`, `endpoint` and `credential_env` for `provider_credential: "openrouter"` and a `typesafe/jev-X.Y` model, and `registry/0025_compactor_provider_keys` refuses to run while an old compactor exists. The later #108 migration replaces that transitional compactor kind with Deciders, as described next; current Runs compact through their Tenant-approved default or explicitly bound custom Decider.

**Context recovery upgrade (breaking):** compaction Decider bindings and approvals are removed (ADR 0125). Recreate incompatible development Agent definitions and Run snapshots.

**Default Binding cutover (#103/#108, breaking):** this undeployed schema uses one current normalization contract. Recreate development Agent versions and Run snapshots whose retained normalization lacks the current default graph; existing immutable definitions are never silently rewritten or carried through an old-closure bridge.

**Upgrading past #153 (breaking):** a `decider` configuration lists its models as ordered `routes` (ADR 0066). Move `provider_contract`, `model`, `threshold` and `state_budget` into one entry of `routes` (#412 renamed `keep_threshold` to `threshold`); an entry may add a later Route such as `{"provider_contract":"openrouter.decisions/1","model":"cloudflare/clef","hosts":["cloudflare","deepinfra","primeintellect"],...}`. Decision Evidence moved to version 4 and records the Route it asked. `execution/0044_decision_routes` refuses to run while a Decision Attempt exists.

**Upgrading past #256 (breaking):** a model or embedding configuration without `provider_credential` now connects only to public addresses. An existing one that points at a private, loopback or in-cluster server, such as a local Ollama, stops with an authority failure until a Deployment Administrator lists its origin in `[keyless_endpoints] permitted_private_origins`, `AIDASH_KEYLESS_PRIVATE_ORIGINS` or the Helm value `keylessEndpoints.permittedPrivateOrigins`.

**Upgrading past #376 (breaking):** Tenant HTTP and MCP tool endpoints, and the remote MCP servers of Agent Plugins, now follow the same rule and share the same list. A tool registered at a private, loopback or in-cluster address is refused when it is called until a Deployment Administrator lists its origin, and registering one is refused with `TOOL_ENDPOINT_FORBIDDEN`. A host name needs HTTPS unless its origin is listed.

The Compose Vite service proxies API requests to the backend container. When
running Vite directly on the host, set `AIDASH_BACKEND` to the backend's URL; Vite
defaults to `http://127.0.0.1:8080` outside Compose.

## Two Deployments

Compose creates `aidash_a`, `aidash_b`, and `aidash_test`. Deployment B needs its own database, identity and port:

```sh
DATABASE_URL=postgres://aidash_server@127.0.0.1:54370/aidash_b \
AIDASH_DEPLOYMENT_ID=aidash://node-b \
AIDASH_ENDPOINT=http://127.0.0.1:8081 \
AIDASH_LISTEN=127.0.0.1:8081 \
cargo run --locked -- serve
```

Nodes of one Tenant reach each other under the Tenant's policy (`node.use`) and need no registration. To let a Node of another Tenant, in this Deployment or another one, exchange work with a Node of yours, a Tenant Administrator registers it on **both** sides with `POST /api/tenants/{tenant}/nodes/{node}/registrations`: the registration of a Node of another Deployment pins its endpoint and Deployment Key by fetching `/.well-known/aidash` and checking the key ID typed from the other side, and a Peer Mapping then binds each sending subject to a local credential. Every Federation request carries a token signed with the sending Deployment's Deployment Key, so no shared secret is configured. Set `[deployment.key] file` in each federating Deployment's settings file. Create the key with `manage deployment-key generate`. For a planned update, read `manage deployment-key status`, then publish another key with `manage deployment-key rollover --expected-current <key-id> --file <path>` (Enterprise also supports `--kms <version>`). The shared database schedule activates it after 24 hours and retires the predecessor seven days later; keep both sources available through the transition. See [normal rollover operations](docs/decisions/nodes-and-federation.md#16-the-deployment-key). Existing record administrators can quarantine a receiving key or confirm a replacement through an independent channel in Settings → Nodes (including catalog-backed deleted Nodes). These controls preserve permissions and enabled state. The environment variables above do not set it. `[deployment] federation = false` refuses Federation with other Deployments. In each Deployment's Tenant, register a research agent and approve it on each Node, because a Catalog Approval applies to one Node. Scoped discovery exchanges metadata over the federation API; no remote database access is needed. Each workspace retains an authoritative home Node.

`manage server` runs the API, outbox publisher and domain-event consumer. All roles publish durable Run activations, while only `manage worker` and `manage serve` pull from the shared activation consumer. Workers run without the management HTTP listener. `AIDASH_WORKER_SLOTS` (default 64) is an upper bound on execution slots; how many steps run at once comes from Step Admission against the Work database pool, and startup logs it (ADR 0153). Set `AIDASH_PROBE_LISTEN` to enable the separate health probe listener. `manage serve` runs both roles. Provision the activation stream once with `aidash activation-provision` using NATS operator credentials and the same Node/namespace settings; runtime credentials do not create it by default. Broker outages retain database recovery. See [worker activation operations](docs/operations/worker-activation.md) for permissions, deadlines, diagnostics and verification. To exercise recovery, stop a **worker** process while leaving its server, PostgreSQL and NATS running, then restart it with the same configuration. The lease expires after 30 seconds. Task and run IDs remain stable.

The `worker step timings` log records the lease claim (`lease_ms`) and the
subsequent step (`step_ms`) separately. The claim excludes broker idle time
and acknowledgement. Within a step, compare `context_build_ms`,
`read_recheck_ms`, `model_call_ms` and `tool_call_ms`. Overlapping calls
of the same kind count once toward elapsed time. Different phases can overlap
and leave other work unmeasured, so their sum can differ from `step_ms`.
Use `model_calls` and `tool_calls` to distinguish fast calls from no calls.
A step without a model call includes `no_model_reason`. The Run and Tenant
are on the worker span. The timings contain no prompts or tool arguments.

Task Layer archives are spooled to one anonymous temporary file per archive
and parsed on Tokio's blocking pool, not on the async workers (ADR 0255).
One process-wide budget bounds this work. `AIDASH_ARCHIVE_SPOOL_BYTES`
(default 17179869184, 16 GiB) caps the spooled bytes held at once.
`AIDASH_ARCHIVE_BLOCKING_OPS` (default 4) caps the concurrent blocking
archive operations. `AIDASH_ARCHIVE_SPOOL_WAIT_SECONDS` (default 120) is how
long a spool waits for room before it fails as retryable. An archive larger
than the whole byte cap fails at once.

## Tools and coordination

Every newly registered Agent retains `thread_read`, `human_request` and `task_outcome` (historical pinned Agent definitions keep their recorded bindings). The other Built-in tools are included by default and can be removed through `remove_default`. Coordinators that delegate subtasks across Nodes or Subnodes retain `task_create`, `task_delegate` and `agent_discover`. A completed Task reports its answer as a Thread Completion Message (with Goal judgment and Deliverables where configured). A coordinator must wait for its subtasks and synthesize their results. Unresolved children require an explicit, audited abandonment before the parent can finish.

To run eligible independent reads from one model response concurrently, set `AIDASH_TOOL_PARALLELISM` to 2–4 on each server or worker process that executes Runs. The default is 1. Existing Agents need no changes. See [parallel read batches](docs/features/parallel-read-batches.md).

A Task can have a Goal that a separate model judges against the working Agent’s transcript. Its final answer and Deliverable appear in a Completion Message. See [Task Goals and Completion Messages](docs/features/goals.md).

`POST /api/threads/{id}/tasks` returns HTTP 400 if the proposed parent and dependency edges would form a cycle. The Thread keeps its previous Tasks and dependencies. Change the parent or dependencies before resubmitting.

Tools are immutable Registry descriptors with provider-owned behavior and a JSON Schema for arguments. For an HTTP integration, register this configuration on its exact Node:

```json
{
  "registry_deployment": "aidash://node-a",
  "provider": "integration.http@1",
  "operation": "invoke",
  "default_alias": "research_lookup",
  "tier": "integration",
  "transport": {
    "transport": "http",
    "endpoint": "https://tools.example.com/research",
    "replay": "unsafe"
  }
}
```

HTTP and MCP tool transports never name a Deployment secret: `credential_env` is rejected on registration, import and installation, and a stored Tool that still carries it is refused when it runs (#296). Tenant-owned secrets for tools are planned in the same Issue.

Bind its exact registered identity in the Agent configuration:

```json
{
  "model": { "id": "model", "version": "1.0.0" },
  "instructions": "Research and publish findings.",
  "bindings": [
    {
      "kind": "tool",
      "target": {
        "registry_deployment": "aidash://node-a",
        "id": "research-http",
        "version": "1.0.0"
      },
      "alias": "research_lookup",
      "narrow": {}
    }
  ],
  "remove_default": []
}
```

The alias stays stable across versions. Run admission saves the complete dependency closure. Subsequent steps use that snapshot while rechecking current resource authority. Agents require no Memory-provider Registry binding; Built-in Memory tools are injected automatically under `deferred@1` exposure when installed and enabled (the minimal configuration above omits `exposure`, which uses immediate exposure and does not inject Built-in Memory defaults), and Agents can bind Sources for reference context. Sandboxed tools, including shell and Python, are built-ins that each Tenant approves before use, and the Deployment offers them only when it runs their provider. See the [Registry capability contract](docs/operations/registry-capabilities.md) for approval, lifecycle operations and the drained upgrade procedure.

MCP and Agent integrations use `integration.mcp@1` and `integration.agent@1` with their configuration under `transport`. An Agent integration creates and delegates a child of the invoking task. HTTP tools propagate `Idempotency-Key`, but HTTP/MCP behavior remains `Unsafe` without a verified provider contract: an uncertain effect pauses for reconciliation and is never automatically repeated. Transport replay labels do not weaken that rule. Native echo and native HTTP fetching are unsupported for ordinary new registrations.

### Blocked failure delivery

A Run in `failure_delivery` has already saved its outcome. Transport failures leave delivery on a timer. After three refusals of that outcome, the Run opens a Repeat Pause. Check the Home Task and the current team assignment, then Resume the Run. Delivery rechecks the Home and accepts a terminal result already recorded there. It does not rerun the model or the failed tool.

A blocked Participant keeps its Task binding. The Work Queue can reuse the slot once no other Participant on the item can still work. A cancelled Run cannot resume, so it checks for settlement hourly after repeated refusals.

## History compaction

Context recovery keeps the original history in the Run's Context Journal and works on a model-visible Context Projection. It does not invoke a compaction Decider. Reported input tokens guide proactive compaction. A local estimate never blocks inference. Only a provider rejection of the minimum request can pause the Run with `context_unreducible`. See the [context recovery contract](docs/protocol.md#context-compaction).

## Generated API client

Reinhardt management routes and the existing Rust request/response schema types define the OpenAPI contract. The public `/api/openapi.json` endpoint and `manage openapi` command export the same document; the command needs no database, broker, or credentials. Other `/api` routes require a bearer token or an authorized dashboard session and selected context.

After changing an API route or type, run `scripts/generate-api.sh`. It exports `openapi/aidash.json` and runs the pinned Orval generator to update `web/src/generated/`. These outputs are ignored by Git, lint and coverage. The dashboard predev and prebuild scripts regenerate them automatically. Dashboard requests and types use these generated files; `transport.ts` supplies authentication/error handling, while `api.ts` reads and reconnects the SSE stream. The Orval transformer exposes unbounded `text/event-stream` responses as `Response`, so the browser can read frames without buffering the entire stream. Do not edit generated files by hand. CI generates them from a clean checkout before building and testing the UI.

## Verification

```sh
trunk fmt --all
trunk check --all --no-fix
scripts/check.sh
```

Trunk owns formatting and linting: rustfmt, Clippy, Prettier, ESLint, Ruff and Taplo. The Rust edition and linter versions are pinned. React Compiler is not enabled, so its incompatible-library diagnostic is disabled for the intentionally mutable TanStack Table/Virtual interfaces; the hook correctness and accessibility rules remain enabled.

Trunk's `trunk-fmt-pre-commit` action formats staged files on every commit. Trunk installs the Git hook the first time it runs in a checkout. Run `trunk git-hooks sync` once in a new clone or worktree before your first commit. The hooks live in the repository's shared Git directory, so every worktree uses them.

PostgreSQL integration tests use `aidash-orm-test-postgres:17-pgvector-0.8.7`,
built by `scripts/build-test-postgres.sh` from the Dockerfile's `test` target.
The multi-node Compose fixture uses `aidash-compose-postgres:17-pgvector-0.8.7`
from its `runtime` target with separate database initialization. The distinct tags
keep Compose rebuilds from replacing the image used by isolated ORM fixtures.

`check.sh` runs Rust unit and PostgreSQL integration tests, builds the dashboard, and executes the two-node acceptance scenario starting from a real Chromium dashboard. It also verifies remote human controls, all four tool transports, and the browser scenarios. The scenario starts real Aidash processes, PostgreSQL and NATS with a deterministic OpenRouter-compatible protocol fixture. The same checks and Trunk lint run in GitHub Actions. Both nodes and workers start with NATS unavailable; the scenario verifies queued events drain after the broker connection is restored. It kills Node B's worker after an external effect but before its result is persisted, restarts the worker, and checks the same run completes with no duplicate effect. Reports are written to `private/acceptance/report.json`.

Golden Path also requires subject-scoped remote execution on these real Node processes. Separate source and receiver tenants, credentials, catalog approvals and Peer Mappings authorize the work. It kills the receiver Worker after a Home message or task completion commits but before its response is delivered, checks recovery of the same admission and Run without duplicate effects, and repeats recovery with a peer outage and with a grant revoked while the Worker is stopped. Cross-tenant/workspace access, disabled Agents, unauthorized dependencies and legacy admission are rejected. The `scoped_remote_execution` report records each scenario, the Worker process IDs and persistent execution IDs without credentials. A successful legacy scenario alone cannot pass this gate.

Use `scripts/test-acceptance.sh` to build the current checkout's binary and frontend before running the full gate. The report includes the Git revision, dirty status, source fingerprint and binary digest; changing the source or binary while the gate runs fails verification. The browser authentication fixture exercises real Bearer-authenticated APIs; it does not establish an OIDC provider login flow.

The script's default run keeps only the browser specs tagged `@golden-path`, which need the state its scenarios create. `scripts/test-acceptance.sh --browser-suite` runs every other browser spec after the Node setup alone, so a Golden Path failure does not hide the browser suite. CI runs the two modes as separate jobs.

The default acceptance run first tests the release Worker with two Tokio threads. Two Agents race to claim one Task, then a coordinator delegates a child. Both cases run with `RUST_MIN_STACK` unset and again with an explicit 32 MiB stack. To run only these checks against an existing release build, use `python3 scripts/e2e_worker_stack.py --binary /path/to/release/aidash` with `manage` in the same directory and Docker Compose available.

The Golden Path starts its own disposable PostgreSQL and NATS Compose services and provisions Workload Certificates for its servers, workers, and migrations.

For browser tests, keep that completed fixture environment running in one terminal:

```sh
cargo build --locked -p aidash-server --bin manage
python3 scripts/golden_path.py --binary "$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"] + "/debug/manage")')" --keep
```

In another terminal:

```sh
(cd web && npm exec -- playwright install chromium)
npm test --prefix web
```

Protocol fixtures verify transport, coordination and recovery. They do not establish live model answer quality or provider-account availability. No commercial model calls are made by these tests.

## Built-in Memory

Built-in Memory stores versioned Markdown documents in PostgreSQL. Agents read them with `Memory Lookup` (`memory_list`, `memory_grep`, `memory_read`) and change them with `Memory Edit` (`memory_amend`); no vector index is involved. Dreaming builds documents from completed Runs and other sources for three scopes: Personal, Node and Tenant. Recovery journals and visibility checks retain the admitted authority across restarts.

An authorized manual retry renews a memory model operation's retry ledger while preserving its cumulative call, token and cost totals. Exhausting any of those durable budgets pauses local and remote Runs with `durable_memory_budget` without failing their Tasks. Recovery offers only a new follow-up Task, whose Run receives a new operation.

See [architecture](docs/architecture.md#memory-contracts), ADR 0241 and ADR 0242 for the design, [memory evaluation](docs/memory-evaluation.md) for what is and is not measured, and [memory recovery](docs/memory-recovery.md).

## Database migrations

Reinhardt owns the app migration graph under `server/migrations/<app_label>/`. The native baseline supports empty PostgreSQL databases and replay of its own history; existing SeaORM or experimental migration databases are not adopted. Run `cargo run --locked -p aidash-server --bin manage -- migrate` through the native management CLI. See the [migration correspondence and maintenance cutover procedure](server/migrations/README.md) before switching deployments.

The PostgreSQL image supplies `pgvector` (`vector`) alongside standard `pg_trgm`. Native history creates and owns an absent `pg_trgm` extension. For a database-scoped, non-superuser application role, an administrator provisions the extensions first, and rollback preserves borrowed extensions. Use an empty database template. The Compose `local-dev-db` preparation command applies this same history and validates both extensions before the backend starts.

### Database roles

Database connections select one explicit authentication mode (`workload_certificate`, `cloud_sql_iam`, or `local`). In `workload_certificate` mode, each Workload logs in with its own certificate. In `cloud_sql_iam` mode, each Kubernetes `ServiceAccount` authenticates passwordlessly through Cloud SQL IAM database authentication and verifies its principal and granted Aidash role at checkout. Migration maps to `aidash_owner`,
which owns the tables. Server and worker map to separate logins that inherit the
`aidash_dml` group's table and sequence grants. The gateways and Runner receive the grants
for their own queries.

On a fresh database the bundled image creates passwordless roles and installs
`pg_trgm` and `vector`. The migration Job runs before application
readiness. See the [external database setup and startup order](docs/orchestration.md).

## CI and coverage

Application PRs run **CI**. Merges into `develop/0.1.0` and other `develop/**`
branches run **Release CI**, which reuses the same validation suite and supplies
the successful source evidence for staging and Release PR automation. Main
pushes retain CI's release verification.

CI runs Trunk, Clippy, eight Rust test partitions, a separate coverage upload, Bruno API contracts, infrastructure checks, collaboration browser tests, and the PostgreSQL/NATS/Chromium acceptance suite in separate jobs. Each Cargo test target belongs to exactly one partition; the inventory is derived from locked Cargo metadata and validated before execution. Dependency caches are isolated by partition. All eight LCOV reports are required and uploaded together under the same Rust coverage flag. `CI Success` requires every CI job to succeed, including the Codecov upload. Use that check for branch protection. Rust coverage uses `cargo llvm-cov` with real PostgreSQL tests and uploads an explicit LCOV file through Codecov OIDC. Codecov measures `crates/` and `server/src/`; tests, migration plumbing and generated API files are excluded. Browser tests establish dashboard behavior and are not included in the Rust coverage percentage.

Cluster recovery, transaction cluster recovery, and isolated capability runtime acceptance are available for manual execution. Run `bash scripts/test-cluster.sh kubernetes` after installing the browser dependencies; use the `transactions` or `remote-memory` profile for those recovery suites. Run `scripts/test-capability-cluster.sh` for isolated capability acceptance. These suites are outside the CI workflow and its `CI Success` prerequisites.

The coverage uploader uses a pinned Codecov CLI from PyPI; see the [download outage and recovery condition](docs/operations/ci-coverage.md).

Run `scripts/test-rust.sh --partition identity` for one partition, or `python3 scripts/rust-test-partitions.py --check` to inspect the complete inventory. Run `scripts/test-rust.sh --coverage` to produce `coverage/rust.lcov` locally (requires `cargo-llvm-cov` 0.8.7 and `llvm-tools-preview`). `scripts/check.sh` runs the full local suite. Cargo and npm lockfiles remain tracked for reproducible dependency resolution.

Tests that start Docker fixtures require Python 3 and the Docker CLI on the same daemon as the tests. Aidash labels each run's containers with `org.aidash.test-owner`. A separate watcher removes that owner's containers and anonymous volumes on exit, including after a forced stop. Injected services stay under their original owner's control. A standalone `aidash-test-env start` still requires `aidash-test-env stop --state-file <path>`.

Use `scripts/test-rust.sh --partition server-unit --filter contention::` for the server library contention fixtures. To isolate the Task Pod placement cycle (#1746), use `--filter tool_yields_the_space_to_dispatch_before_retry`. Both commands use the CI defaults of an isolated admission profile, a disposable media spool, two test threads and an 8 MiB test stack. Unset `AIDASH_CAPABILITY_PROFILE`, `AIDASH_WORKER_SPOOL_DIR`, `RUST_TEST_THREADS` and `RUST_MIN_STACK` to use these defaults. Test thread stacks do not measure the service worker stack. Use the worker stack acceptance check separately.

Run `npm exec --yes --package=@usebruno/cli@3.1.3 -- scripts/test-bruno-api.sh` with the test PostgreSQL and NATS services running to verify the real HTTP API. The [Bruno collection](server/tests/bruno/README.md) checks all 281 native endpoints with 3–10 scenarios each, including scoped authorization, input rejection, state changes, browser cookies/CSRF, finite SSE replay and frontend caching against a disposable database and the compiled server. Sanitized reports include the source revision and executable hash.

Third-party attribution for adapted code is in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

HTTP request logging, admission limits, SSE capacity, and the optional Prometheus
listener are documented in [HTTP protection and observability](docs/operations/http-observability.md).

## Desktop client

The [Tauri 2 desktop client](desktop/README.md) bundles the shared dashboard and connects to an existing local or remote Aidash server. It supports external-browser Google sign-in and persistent OS-protected credentials.

## License

Aidash is licensed by component. Original Aidash material outside `enterprise/` is Apache-2.0. Material under `enterprise/` is BUSL-1.1 with the parameters in [enterprise/LICENSE](enterprise/LICENSE). Third-party material keeps its own terms; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

The [scope notice](LICENSE) is the root statement. [docs/licensing.md](docs/licensing.md) explains the component rule, the earlier notices and the Apache-2.0 transition, [CONTRIBUTING.md](CONTRIBUTING.md) states the contribution terms, and [COMMERCIAL-LICENSING.md](COMMERCIAL-LICENSING.md) covers commercial and production use.

## Deployment Marketplace Connections

Registry imports immutable plugin copies from GitHub or a configured standalone
Marketplace. An import URI is `marketplace://<plugin-uuid>/<semver>`; it never
supplies an endpoint, Library owner or credential. Configure an optional
`[marketplace]` endpoint and one `[[marketplace.connections]]` per local Tenant:

```toml
[marketplace]
endpoint = "https://marketplace.example.com"
poll_seconds = 60

[[marketplace.connections]]
tenant = "brave-otter-12345678"
connection_id = "00000000-0000-0000-0000-000000000001"
owner_account_id = "00000000-0000-0000-0000-000000000002"
owner_tenant_id = "brave-otter-12345678"
secret_file = "secrets/marketplace-connection"
```

The Marketplace must authorize the Connection and its enrolled Library owner.
For a personal Library, omit `owner_tenant_id` and provide
`personal_identity_id`, the retained local External Identity UUID whose Personal
Tenant receives the copy. The default exception also requires an online shared
authentication binding proving that Identity belongs to the Connection owner
Account; a configured local UUID alone is insufficient. Independent Deployment
sign-in cannot infer this association from email. Importing that personal Library
without that proof or into any other Tenant
requires an explicit `marketplace.personal_library.import` policy; the default
Tenant administrator wildcard alone does not grant it. Local `registry.create`
is checked before fetching and again before storing.

The client refuses redirects and validates the returned plugin/version binding,
canonical file paths, base64, size limits, tree digest and Agent Plugin schema.
Registry retains the Tenant-local copy and its authoritative acquisition expiry.
Expired acquisitions refuse new Agent versions and Runs; an authorized renewed
acquisition can update the receipt without replacing the pinned bytes or source.
Configured Connections synchronize Recalls periodically. Learned Recalls survive
Marketplace outages and Connection removal and refuse new Runs of that plugin
version; they do not cancel admitted Runs or delete local copies. An offline
Deployment learns newly issued Recalls only after synchronization. Normal local
execution does not contact the Marketplace. These supported-runtime checks do
not prevent the person running a Self-hosted Deployment from modifying its runtime or copying already
delivered content; this is not a DRM guarantee.
