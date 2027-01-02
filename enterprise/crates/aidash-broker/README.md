# Credential Broker

`aidash-capability` defines the wire contracts. The `aidash-broker` Cloud Run
binary calls Google Cloud through `aidash-gcp` and has no database. Self-hosted
deployments can read pinned versions from the local Store instead.

## Admission and authority

The worker mints a compact EdDSA JWS after the operation's existing policy
decision, using the pinned Cloud KMS `EC_SIGN_ED25519` version. KMS receives the
raw JWS signing input in `data`, with CRC32C integrity verification. Private
signing keys never leave KMS. Workers log the `jti` and Token Subject.

The broker verifies injected public keys indexed by `kid`, issuer, its own
environment audience, a maximum 60-second lifetime, numeric pinned secret
version, operations, and the model. Token expiry applies at admission. A
token can be used more than once until expiry.

Both roles require `AIDASH_BROKER_AUTHORITY_URL`, the public address of the
environment's server with the path `/internal/broker/run-active`. Only loopback
IPs may use HTTP. The broker sends the signed `RunSubject` (Workspace, Task, Run,
execution generation and call) by POST before reading a secret, before dispatch
and every second while the answer arrives.

No secret is shared. The broker gets an ID token for that address from its
metadata server and sends it as the bearer token. The server checks Google's
signature, the audience and that the account is the `service_account` of one of
its own two brokers.

| The server                                                       | A new call                          | An answer under way             |
| ---------------------------------------------------------------- | ----------------------------------- | ------------------------------- |
| says yes (204)                                                   | goes on                             | goes on                         |
| says no (401 or any other reply not below)                       | 403                                 | is cut at once                  |
| gives no answer (no reply in 2 s, 5xx, 408, 429, or no ID token) | 503, before the key is read or used | is cut after 10 s without a yes |

The broker logs `the server does not know this broker` for a 401. Then
`AIDASH_BROKER_AUTHORITY_URL` differs from the server's `AIDASH_ENDPOINT`, or
the `service_account` in the server's settings is not the account that the
broker runs as.

The Key Material role also answers the Tenant Configurator, which runs in the
server and in no Workspace. The server signs those tokens with its own key.
`AIDASH_CONFIGURATOR_PUBLIC_KEYS` (a JSON map from `kid` to PEM) and
`AIDASH_CONFIGURATOR_ISSUER` name that key; set both or neither. The broker does
not start if one of the keys is also in `AIDASH_CAPABILITY_PUBLIC_KEYS`. The key
that verified a token decides its subject: the worker's speaks for Runs and
maintenance, the server's for one answer of the Configurator. For such a token
the broker posts the `TurnSubject` (Tenant, session, message and call) and the
Connection to the same endpoint, at the same moments. The audit entry has a null
`workspace_id`. Without the two variables every such token is
`401 capability_unknown_kid`.

The Tenant Secret role takes the same subject for the keys of Anthropic, Google
and OpenAI, which are secrets of the Tenant. It asks about the secret instead of
the Connection, and needs no variable of its own, since it already accepts the
server's key. The broker can ask about no other subject, so a call for one to
`api.anthropic.com`, `generativelanguage.googleapis.com` or `api.openai.com` is
`403 secret_destination_refused`.

Deploy the Broker before Workers start signing the new output policy
([ADR 0005](../../../docs/adr/0005-capability-tokens-are-the-only-broker-authentication.md)).
Legacy numeric grants remain finite. A `ModelDefault` grant has no finite
Broker ceiling on output per call. Anyone replaying it before expiry can
consume the provider's full default output on each admitted call. The server
reserves the estimate before dispatch and settles the original attempt when
the provider reports usage. Short expiry, Credential rate limits,
model and ZDR pinning, and audit logs limit this exposure or make it visible.

Cloud `WorkspaceAccess` checks the Workspace, Run generation and active
credential metadata before minting. Runs use the credential ID pinned at
admission. Maintenance uses the Workspace's current binding. The broker
requires the subject and claims to name the same Workspace. An unknown
Provider Catalog ID returns `403 capability_workspace`.

Maintenance subjects specify a purpose independently of the operation.
`reference_indexing`, `memory_indexing` and `memory_retrieval` allow embeddings.
`script_tool` allows one finite-capped chat operation or a separate discovery
operation for route and Data Protection catalog lookups.

The broker derives the secret resource exclusively from its configured BYOK
project number, environment prefix, signed Provider Credential UUID and Workspace ID.
It never accepts a secret path, upstream base URL or workspace override from an
HTTP request. Provider Catalog v1 fixes OpenRouter to
`https://openrouter.ai/api/v1`; tests replace this privately with a loopback
provider. Redirects are disabled, and inbound `Host`, forwarding, authorization
and other headers are never copied upstream.

## HTTP contract

The endpoint returned to workers ends with `/api/v1`; integrations append
their existing paths unchanged.

| Operation  | Method and broker path                 | Success response limit |
| ---------- | -------------------------------------- | ---------------------- |
| chat       | `POST /api/v1/chat/completions`        | 1 MiB                  |
| chat       | `POST /api/v1/responses`               | 1 MiB                  |
| discovery  | `GET /api/v1/models/{model}/endpoints` | 2 MiB                  |
| discovery  | `GET /api/v1/endpoints/zdr`            | 8 MiB                  |
| embeddings | `POST /api/v1/embeddings`              | 1 MiB                  |

A Chat or Responses capability signs its output policy. `ModelDefault` requires
omission of all output limits. `Capped(n)` requires a positive integer at most
`n` under `max_tokens` for Chat or `max_output_tokens` for Responses. Aliases
are rejected in both modes. A missing, null, unknown or conflicting claim
cannot authorize default output. Discovery requires an empty GET body, and embeddings authorize no completion.
Generative calls must name the exact model, omit the
`models` fallback field, and set both `provider.zdr: true` and
`provider.require_parameters: true`. The latter rejects routing to endpoints
that [ignore requested parameters](https://openrouter.ai/docs/guides/routing/provider-selection#requiring-providers-to-support-all-parameters).
OpenRouter embeddings
must name the exact model and set ZDR. An embedding input is one text string or
one inline base64 image in the single-image request shape; remote URLs and
multiple inputs are rejected. Text-only embedding requests remain limited to
1 MiB. Model discovery paths use the shared Provider Credential model-ID
validator, including single-segment and multiple-
segment IDs, and must exactly match the signed claim; ZDR discovery is an
operation-wide catalog. Chat requests are limited to
16 MiB, as are embedding request bodies, so the application's 8 MiB raw-media
allowance fits after base64 encoding and JSON framing. Other request bodies remain limited to 1 MiB.
Query strings, absolute URIs, percent-encoded paths, empty segments and
path traversal are rejected. Violations are rejected, never rewritten.
OpenRouter's [model fallback list](https://openrouter.ai/docs/guides/routing/model-fallbacks)
would add authority outside the single signed model, so even empty, null or
same-model fallback lists are rejected before Key Material lookup.
The Broker rejects top-level `max_completion_tokens`, including equal or null
values. A Provider Tool may still carry an approved internal completion cap.
The Broker checks the tool's parameters and call count against its signed
Binding. Unsigned provider-executed tools are rejected before Key Material lookup.

For both Chat and Responses the only accepted `plugins` value is
`[{"id":"context-compression","enabled":false}]`. Workers also send
`transforms: []` on Chat and `truncation: "disabled"` on Responses.
A conflicting transform, truncation mode or extra plugin is refused.
Verify that the account allows request overrides before relying on page
delivery evidence, and verify again when routing or account settings change.

Top-level `web_search_options` is also rejected: OpenRouter can activate
[native search](https://github.com/OpenRouterTeam/docs/blob/main/guides/features/plugins/web-search.mdx)
with a separate provider charge without a plugin or function tool.
The legacy `x_search_filter` activation field is rejected, as is any
`preset` field: [server-side presets](https://openrouter.ai/blog/tutorials/presets/)
can merge additional tools and options after admission checks.
Chat output is text-only: omit `modalities` or use exactly `["text"]`. Non-text
or malformed modalities and any `image_config` or `audio` field are rejected
before Key Material lookup. Image and audio input in `messages` remains supported.
Inference `service_tier` must be absent or exactly `"default"`. Any `speed`
field is rejected, including null or malformed forms; OpenRouter treats
[`speed: "fast"` as a premium tier alias](https://openrouter.ai/docs/cookbook/coding-agents/claude-code-integration#fast-mode).
Other tiers, aliases
and malformed values are rejected before Key Material lookup because the
capability does not authorize a separate [pricing tier](https://openrouter.ai/docs/guides/features/service-tiers).
Embeddings require one string `input` within the existing 1 MiB request bound;
batch arrays, token arrays, missing and malformed inputs are rejected before
Key Material lookup, matching the application's single-vector contract.
A `cache_control` key is rejected before Key Material lookup unless the signed
`cache_breakpoints` claim is set. Explicit
[prompt-cache writes](https://openrouter.ai/docs/guides/best-practices/prompt-caching)
are priced above ordinary input, so the worker's issuer sets the claim only for a
request that carries breakpoints: its Run's model accepts them and its Agent does
not say `prompt_cache: off` (ADR 0115). With the claim,
`cache_control` is accepted only as exactly `{"type":"ephemeral"}` on a
`messages[*].content[*]` text part, at most four times across the request. That
covers the end of the system message, the last history part of the user
message and, on GPT-5.6 and later, the previous step's position; a message whose
`content` is a plain string cannot carry one. Any other
location (a message, an image or audio part, `tools`, `provider`, the request
root or anything nested), any other value (a different `type`, a `ttl`, extra
keys, `null`) and a fifth breakpoint are `403 capability_claim_violation`.
Tokens without the claim keep their previous wire shape, and a broker that
predates the claim reads them unchanged.
Chat and embeddings bodies that repeat an object member name at any depth,
including through escapes such as `cache\u005fcontrol`, are
`403 capability_claim_violation` before Key Material lookup. Admission inspects
a parsed value but the broker relays the original bytes, so a duplicate could
otherwise hide an unauthorized first member from these checks.
Message content supports text, inline base64 image data URLs and base64
`input_audio`. Remote URLs and unsupported media content types are rejected
before Key Material lookup. MIME/format and file signatures use the domain's
media validation; decoded media across all messages must fit the application's
8 MiB aggregate and eight-part limits. The separate 16 MiB wire limit remains.

Capability failures use `401` for signature, key, expiry or audience failures,
and `403` for workspace, credential, operation, model or claim violations:
`{"error":{"class":"capability_violation","code":"capability_<reason>"}}`.
Workers must treat these as
non-retryable configuration/mint errors, including expiry; never re-mint to
retry. Unavailable pinned Key Material returns `403 capability_credential`.
A Chat or Responses body above 16 MiB returns `413 broker_request_body_too_large`
before forwarding. A recognized upstream size refusal returns
`400 provider_context_overflow` or `413 provider_payload_too_large` in
`error.code`. A bare upstream 413 means payload size. A failed request read,
timeout or unavailable provider returns `error.class` of `uncertain_failure`.
The Broker reads up to 16 KiB of upstream error data for classification and
discards raw messages and redirect `Location` headers.

Streams relay chunks before upstream completion without accumulating the body.
Their total-byte limit equals the non-streaming limit. The total inference
deadline includes request reads, Key Material lookup, upstream admission and
response reads. It is at most 3600 seconds. Disconnects and truncated streams
are audited. Audit entries contain `jti`, subject, Workspace, Provider Credential,
version, provider, model, operation, status, latency and numeric `prompt_tokens`,
`completion_tokens` and `total_tokens` fields (omitted when unavailable);
SSE usage is read from final chunks. Bodies, tokens, arbitrary usage fields and
Key Material never enter logging. v1 does not write audits back to Aidash.

The in-memory cache uses `(Workspace, credential, version)` and a 60-second TTL, with
`SecretString` holding Key Material. The per-instance Provider Credential token
bucket defaults to 5 requests/second and a burst of 20. The minimum burst is 3:
one media inference makes two concurrent discovery requests and one chat call.
Runtime and Terraform reject smaller bursts. Cache and rate-limit
bookkeeping are bounded to 10,000 entries. Cross-instance rates are approximate.

## Tenant Secret role

`AIDASH_BROKER_ROLE=tenant-secrets` selects the Tenant Secret role (ADR 0095,
ADR 0096). When the variable is absent or empty the binary runs the Key Material
role described above; any other value fails startup. The Tenant Secret role has
its own prefix, audience, issuer map and public keys, and uses a separate
identity from the Key Material role.

It receives `AIDASH_TENANT_SECRET_PREFIX` (the `aidash-<environment>-tsec-`
namespace), `AIDASH_SECRET_CALL_AUDIENCE` (`<environment>-tsec`),
`AIDASH_SECRET_CALL_ISSUERS` (a JSON map from `kid` to the one issuer that key
may speak for), `AIDASH_CAPABILITY_PUBLIC_KEYS`, `AIDASH_BYOK_PROJECT_NUMBER`
and the shared rate and timeout variables. `AIDASH_WEBHOOK_VERIFY_ISSUERS`
contains only the server signing keys, and only they may speak for the Tenant
Configurator. A `kid` absent from the issuer map is
unknown, and a token whose `iss` disagrees with its `kid`'s issuer is refused.

Workers and the server call `{METHOD} /v1/forward{rest}` with the Tenant Secret
Capability Token in `x-aidash-secret-call`; inbound `Authorization` is always
stripped. The broker verifies the token, checks the method against the signed
`methods`, joins `{rest}` under the signed `path_prefix`, and keeps the raw
query. Each segment is percent-decoded for checking only: empty or `.`/`..`
segments, a decoded `/`, `\`, `%`, NUL or another control byte, and malformed or
double encoding are refused, while the original still-encoded path is
forwarded. It then reads
`projects/<project-number>/secrets/<prefix><secret>-<workspace>/versions/<version>` through
the Tenant Secret source, opens the sealed payload, and requires the token's
destination host (without its port) to be one of the sealed hosts. Reads are
cached for 60 seconds by `(Workspace, secret, version)`. The destination is decided by
`aidash_domain::keyless::destination` with no permitted private origins: an IP
literal must be public, and a name is resolved by the public-only client at
connect time. The outbound client follows no redirects and uses no proxy.
Request and response bodies stream. A request without `Transfer-Encoding` and
with an absent or zero `Content-Length` sends no body; a declared length is
forwarded exactly. All upstream response headers pass through except hop-by-hop
headers, headers named by the response's `Connection`, and `Content-Length` when
the body is re-streamed. `cache-control: no-store` is the default when upstream
sends none. The signed `max_response_bytes`, when present, cuts the response
stream. `mcp-session-id`, `last-event-id`, `content-type` and `accept` pass
through. The per-secret token bucket is keyed by Workspace and Tenant Secret.

Connection calls use a separate token bound to the Workspace and Connection.
The broker resolves the client and grant in that Workspace. A refresh that may
have rotated a grant returns `refresh_uncertain` if its response is unreadable
or the broker could not persist the result. Avoid replaying that refresh.

For Duty webhooks the server calls `POST /v1/webhooks/verify` with the dedicated
Capability Token in `x-aidash-webhook-verify`, `x-aidash-signature` and the
original body of at most 256 KiB. The token has its own type and audience and
names the Workspace, Duty and numeric Secret Manager version. The broker reads
that version without using the forwarding cache, returns `{"valid":true}` or
`{"valid":false}`, and records `webhook_verify` with Workspace, Duty and result.

Broker-owned errors are `{"error":"<code>"}` with `x-aidash-broker-error` and,
once a token is verified, `x-aidash-correlation: <jti>`:

| Code                         | Status | Meaning                                                                             |
| ---------------------------- | ------ | ----------------------------------------------------------------------------------- |
| `broker_rejected`            | 401    | signature, key, type, audience, expiry or another claim violation                   |
| `broker_rejected`            | 403    | Run generation is stale or its status cannot be verified                            |
| `secret_destination_refused` | 403    | method, path, sealed host or public-address refusal                                 |
| `secret_unavailable`         | 404    | version missing, disabled or destroyed, or a payload that is not sealed             |
| `rate_limited`               | 429    | per-Tenant Secret bucket                                                            |
| `refresh_uncertain`          | 502    | a Connection refresh may have rotated a grant                                       |
| `upstream_unreachable`       | 502    | destination connect, TLS or timeout failure                                         |
| `broker_unavailable`         | 503    | Secret Store or another broker dependency is unavailable (Deployment Administrator) |

Upstream statuses pass through, including redirects, which are never followed.
Each request writes one `secret_call` structured line with the Workspace, Workspace
Secret, version, destination host, a 16-character SHA-256 path digest, method,
status, bytes in and out, `jti`, subject kind and duration. Values, header values
and bodies never enter logging.

## Deployment and verification

Build from the repository root:

```sh
docker build -f enterprise/crates/aidash-broker/Dockerfile -t aidash-broker .
cargo test --locked -p aidash-capability
cargo test --locked --manifest-path enterprise/Cargo.toml -p aidash-broker -p aidash-gcp
python3 -m unittest discover -s enterprise/infra/gcp/tests -p test_broker_terraform.py -v
bash enterprise/infra/gcp/check.sh
```

Human-run bootstrap receives `byok_broker_environments`, a set of retained
environment IDs. It creates `aidash-<environment_id>-broker` service accounts
in the shared application project and outputs `broker_service_accounts`, a map
from environment ID to email. It also owns the permanent per-environment KMS
key ring and Ed25519 signing key and exports their IDs in `broker_signing_keys`.
Both resources have Terraform destruction protection. Keep this bootstrap set
when disabling the broker or retiring its VM: automation does not own key lifetime.
`broker_signing_region` is restricted to `us-central1`, matching the managed
environments root, so bootstrap cannot create permanent keys that the root
cannot consume.
Bootstrap alone grants these accounts the BYOK
custom role `aidashByokBrokerRead` (`secretmanager.versions.access`,
`secretmanager.versions.get`, `secretmanager.secrets.get`), conditioned on
`projects/<project-number>/secrets/aidash-<environment_id>-cred-`. Deploy automation
cannot grant BYOK read access. Secret Manager IAM Conditions use project
numbers, as specified by the
[official resource-name reference](https://cloud.google.com/iam/docs/conditions-resource-attributes).

`enterprise/infra/gcp/modules/credential-broker` consumes #136's `byok_project_id`,
`secret_prefix`, bootstrap-created `broker_service_account_email` and stable
`signing_key_id`. It creates no service account, signing key or BYOK-project IAM.
In the environment
controller's `credential_brokers[environment_id]` configuration, set
`broker_service_account_email` and `signing_key_id` to the corresponding
bootstrap map entries before
enabling the broker, and leave `image` out: the digest comes from the reviewed
`enterprise/infra/gcp/environments/broker-image.json`. Cloud Run uses that account; human-run
bootstrap grants deploy automation `roles/iam.serviceAccountUser` on it in the
application project, because an IAM deny policy stops deploy changing its policy. The VM runtime
holds only `roles/cloudkms.signer` on the signing key and no broker role. Public
keys come from Terraform's KMS version data sources; the broker never calls KMS
at runtime. Module tests prove it cannot create a second BYOK read grant;
bootstrap tests own the proof that its binding is the only `versions.access`
grant in the BYOK project.

Managed `credential_brokers[environment_id]` also accepts `signing_version`
(default `"1"`) and `verification_versions` (default `["1"]`). After a human
whoever runs the Deployment creates and enables a replacement KMS version, set, for example,
`signing_version = "2"` and `verification_versions = ["1", "2"]`. The worker
descriptor selects version 2 while the broker verifies both versions. Keep the
old public key until all capabilities signed with it expire, then remove it from
the verification set. The stable bootstrap `signing_key_id` stays unchanged.

Mock lifecycle plans prove disable, re-enable and environment removal change
only the service/signing grant; bootstrap key and key-ring plans remain no-ops.
Automation also refuses any plan that would delete a KMS key, key ring or version.
Broker changes that remove or replace a live service drain all affected workers
before any Terraform apply, including applies triggered by another interrupted VM.
If preflight or Terraform fails, the controller attempts to restore admission on
every successfully sealed host and reports restoration failures for reconciliation.
Operation-budget expiry follows the same restoration path, with a fresh bounded
180-second cleanup allowance before the original deadline is re-raised.
Non-deployment early exits, including pending builds, restore broker-presealed
admission for a still-running, published release. When broker intent changes
the managed settings descriptor, reload the existing release and verify its
original source SHA before restoring admission, even while a new build is
pending. Reconcile descriptor differences even after an earlier broker apply
completed and its controller exited before reloading the application.
Record the descriptor so reconciliation does not repeat the reload;
reload failure keeps the release gated. Failed deployments that were
deliberately gated, stopped hosts and retired hosts remain gated.

### If a pre-merge draft was applied

This change has never been applied to a Cloud environment. If anyone applied
an earlier draft that kept keys in the environments state, pause automation and
back up both remote Terraform states before switching ownership. Keep the same
key IDs and `broker_signing_region`; Cloud KMS [key names cannot be reused after
deletion](https://docs.cloud.google.com/kms/docs/resource-hierarchy).
For each existing environment (shown as `test`), import the existing resources
into the initialized bootstrap state, then remove only their old state addresses:

```sh
terraform -chdir=enterprise/infra/gcp/bootstrap import 'google_kms_key_ring.capability["test"]' 'projects/PROJECT/locations/us-central1/keyRings/aidash-test-capability'
terraform -chdir=enterprise/infra/gcp/bootstrap import 'google_kms_crypto_key.capability["test"]' 'projects/PROJECT/locations/us-central1/keyRings/aidash-test-capability/cryptoKeys/capability'
terraform -chdir=enterprise/infra/gcp/environments state rm 'module.credential_broker["test"].google_kms_crypto_key.capability[0]'
terraform -chdir=enterprise/infra/gcp/environments state rm 'module.credential_broker["test"].google_kms_key_ring.capability[0]'
```

Use the imported `broker_signing_keys` output in `credential_brokers`. Review both
plans and require no key/key-version destruction or replacement before any apply
or automation resume. These are manual state/import steps; no migration
automation or Cloud mutation runs as part of this implementation.

### Runtime composition

The deploy pipeline is an accepted trust root (ADR 0005). Its shared-project
`roles/iam.serviceAccountAdmin` and ability to redeploy broker code mean the
bootstrap split alone cannot protect Key Material from a compromised pipeline.
Issue [#151](https://github.com/kent8192/aidash/issues/151) adds an IAM deny
policy for the impersonation path, a digest-pinned broker image, a protected
deploy Environment and alerts; see "Deploy pipeline boundary" in
[`enterprise/infra/gcp/README.md`](../../infra/gcp/README.md). Broker redeploy stays an
accepted residual risk. Sandbox verification is
[#152](https://github.com/kent8192/aidash/issues/152). No Cloud infrastructure has been applied.

Workers configure `[provider_credentials.broker]` with the module's
`worker_configuration` (`endpoint`, `issuer`, `audience`, `kid`,
`service_account`). Its audience must equal the Store's environment. Managed environments put the non-secret
Store/broker descriptor in VM metadata. Host bootstrap writes it into a
read-only mounted settings directory and sets `AIDASH_PROVIDER_CREDENTIAL_SETTINGS`.
Set `provider_credentials.tenant_secret_broker` to the Tenant Secret
broker's endpoint, issuer, audience, key version and service account. Use a
separate audience.
The server, worker and gateway need the same fingerprint key of at least 32
bytes through `provider_credentials.fingerprint_key` or
`AIDASH_PROVIDER_FINGERPRINT_KEY`. They derive a separate Run signing key from it.
They cannot decrypt Tenant credentials. Enablement, key-version changes and disablement wait for active
work to drain before reloading application settings, without restarting VM power.
Startup composes `MetadataTokenSource`,
`KmsTokenSigner` and `CapabilityIssuer` in the worker process. `WorkspaceAccess`
reloads active metadata and the current numeric pin on every call; it uses the
Run's admitted ID or the current local Maintenance binding. Inference adapters
attach the exact model, operation and approved output bound immediately before
resolution. BYOK model deadlines above 3600 seconds are rejected at the shared
Registry registration/import/Marketplace validation boundary and before use.
BYOK model IDs use catalog path segments with a maximum of 256 bytes, checked
by the same domain rule at Registry admission and capability minting.

The server composes a second `CapabilityIssuer` for the Tenant Configurator. It
names the endpoint and audience of `[provider_credentials.broker]` and signs with
the issuer and key of `tenant_secret_broker`. Deploy the broker with the server's
public key before a server that signs with it
([ADR 0005](../../../docs/adr/0005-capability-tokens-are-the-only-broker-authentication.md)).

Cloud Run uses internal ingress with its invoker IAM check disabled and default
egress. Production defaults to 1 minimum instance; other environments use 0.
Maximum instances default to 10 and the Cloud Run request timeout to 3600 seconds.
The module's `timeout_secs` accepts integers from 31 through 3600 and injects a
broker inference deadline 30 seconds shorter (3570 seconds by default). This
leaves headroom for upstream cancellation, the response and audit before the
platform closes the request. Each instance explicitly uses 1 GiB of memory,
one CPU and a maximum of four concurrent requests to bound buffered media and
JSON parsing copies.
Bootstrap rejects overlapping credential prefixes such as `prod` and
`prod-cred-blue`; environment composition also checks managed environments that
have no broker. The existing nonproduction environments root remains nonproduction;
its opt-in `credential_brokers` configuration is forwarded by the controller.
The module can also be composed by a production root. PR previews cannot enable
a broker. Apply the human-run bootstrap with #136's BYOK roles and #137's
broker identities and read bindings before enabling it.

The module returns non-secret `worker_configuration` with endpoint, issuer,
audience and KMS `kid`. The broker receives numeric project number, environment
prefix, public keys and rate/timeout settings as environment variables. No
provider Key Material or private signing key is deployed in environment config.

After #158 supplies provider OAuth acquisition, an optional live OpenRouter
smoke test is separate evidence: in an enabled staging environment, obtain a
Provider Credential through Provider Authorization, bind it to an approved
model, execute a small authorized Run, and
check worker/broker audits share `jti` with successful status and token usage.
Rotate through Provider Authorization and verify the next call names the new
pinned version, then revoke it and verify admission fails. Do not print tokens,
Key Material or request bodies. A live test is not required for deterministic
fake-provider acceptance.
