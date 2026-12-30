# HTTP protection and observability

The [v0.1.0 nonfunctional release requirements](nonfunctional-release.md) list
the availability, latency and alert decisions and evidence needed for release.
The settings and metrics below are mechanisms; their defaults are not SLOs.

The server applies process-local protection to the public router, including
static-file responses, API errors, authentication routes and federation routes.
No cluster-wide quota or automatic request retry is introduced.

## Configuration

| Variable                               | Default | Meaning                                                                                                     |
| -------------------------------------- | ------- | ----------------------------------------------------------------------------------------------------------- |
| `AIDASH_HTTP_TIMEOUT_SECONDS`          | `30`    | Deadline for body reception and response headers, except as described below the table (1–3600 seconds)      |
| `AIDASH_POLICY_WAIT_SECONDS`           | `10`    | Longest wait of an Authority Change (1–3600 seconds); must be under half of `AIDASH_HTTP_TIMEOUT_SECONDS`   |
| `AIDASH_HTTP_CONCURRENCY`              | `128`   | Shared admitted requests, including body reception and responses (1–65536)                                  |
| `AIDASH_SSE_CONNECTIONS`               | `128`   | Active SSE response bodies (1–65536)                                                                        |
| `AIDASH_AUTH_RATE_BURST`               | `30`    | `/auth/*` burst per socket peer IP, except discovery; refill one request every 2 seconds                    |
| `AIDASH_AUTH_DISCOVERY_RATE_BURST`     | `10`    | `POST /auth/login` email discovery burst per client IP, separate from `/auth/*`; refill one every 6 seconds |
| `AIDASH_API_RATE_BURST`                | `120`   | Authenticated API burst per tenant/subject, or Deployment Administrator; refill 10 requests/second          |
| `AIDASH_PEER_RATE_BURST`               | `240`   | Federation burst per authenticated node; refill 20 requests/second                                          |
| `AIDASH_AUTH_RATE_PERIOD_MS`           | `2000`  | Refill interval per auth request                                                                            |
| `AIDASH_AUTH_DISCOVERY_RATE_PERIOD_MS` | `6000`  | Refill interval per sign-in discovery request                                                               |
| `AIDASH_AUTH_TRUSTED_PROXY_IPS`        | unset   | Comma-separated proxy IPs or CIDRs allowed to provide a single `X-Real-IP`                                  |
| `AIDASH_API_RATE_PERIOD_MS`            | `100`   | Refill interval per API request                                                                             |
| `AIDASH_PEER_RATE_PERIOD_MS`           | `50`    | Refill interval per federation request                                                                      |

Burst settings accept 1–100000; refill intervals accept 1–3600000 milliseconds.
Invalid limits fail startup. Bootstrap injects the validated settings into the
Reinhardt Gateway shared by the public router.

A Federation Home command (`/federation/v0.1/scoped/execution/commands`) may
itself prepare and activate another grant, so its response deadline is at least
the sender's 75-second command budget even when `AIDASH_HTTP_TIMEOUT_SECONDS` is
shorter. A peer discovery read (`/federation/v0.1/scoped/discover`) lists the
receiver's catalog and decides every entry, so the sender allows it the
25-second composite-read budget and the receiver's response deadline is never
shorter. Every other route keeps the configured deadline.

An App API call that waits for a Script tool, an Agent or a model, and the
registration of a Script tool, which runs its example tests, may answer up to
630 seconds after the request; the request body must still arrive within
`AIDASH_HTTP_TIMEOUT_SECONDS`. Such calls may hold half of
`AIDASH_HTTP_CONCURRENCY`, and those of one Tenant an eighth. Beyond that they
are refused before they start any work: the App API reports the error code
`UNAVAILABLE`, and the Registry answers **503**.

The native listener acquires an application admission permit before collecting a
request body. It rejects bodies above 1 MiB by default, 6 MiB for the scoped
file-transfer routes carrying Base64-encoded chunks, or 16 MiB for one
resumable upload part, `PATCH /api/uploads/{id}` (128 concurrent requests ×
16 MiB is the 2 GiB API memory limit; ADR 0168), and
times out incomplete body reception. The permit remains held through handler
completion or cancellation. The native transport hook is supplied by
[reinhardt-web#6737](https://github.com/kent8192/reinhardt-web/pull/6737).

Global overload, SSE capacity exhaustion and temporary database errors return **503** with `Retry-After: 1`.
Rate limiting returns **429** with `Retry-After`. An HTTP response-start timeout
returns **504**. Body-size rejection returns **413**. Request IDs, private-route
headers and HTTP metrics also cover these errors, including overload rejected by
the native admission hook before the body is read. The exception is a **413** or
**408** that the native transport itself returns while collecting an admitted
body: Reinhardt answers those before the Gateway runs and offers no hook to
finalize them, so they carry no request ID and are absent from the HTTP series.
Client disconnection or timeout cancels the HTTP future;
it does not undo a committed task or stop an already scheduled agent. Clients
must reconcile durable state before retrying a mutation.

API and federation rate limits run after authentication. Authentication failures
retain their existing status and do not consume another subject's budget.
Governor state is shared across router clones and routes, and stale keys are
pruned every 1024 requests. Multiple replicas have independent budgets.

`/auth/*` uses the TCP peer address supplied by Reinhardt in `Request::remote_addr`.
By default it ignores all
forwarded headers. To preserve separate client budgets behind a trusted reverse
proxy, set `AIDASH_AUTH_TRUSTED_PROXY_IPS` to its socket IPs or CIDR networks
(`10.4.0.0/14`; a plain IP matches only itself, host bits are refused). Only those
peers may provide `X-Real-IP`, which must contain exactly one IPv4 or IPv6 address.
Missing, malformed or repeated headers fall back to the socket peer. `Forwarded`
and `X-Forwarded-For` remain ignored. The trusted proxy must overwrite incoming
`X-Real-IP`, and application ports must be restricted to that proxy. On GCP the
Environment edge Pod (Caddy in front of the Nginx admission listener) is that
proxy: the app chart trusts the Pod CIDR and a NetworkPolicy admits backend
ingress only from the edge Pods. Caddy derives identity from its client
connection and Nginx replaces `X-Real-IP`.
Embedded servers
must also provide the socket peer; in-process Reinhardt requests can set `remote_addr`.

## Logs and request IDs

Default `RUST_LOG=aidash=info` includes one response log with the request UUID,
HTTP method, route template, status and response-start latency. The logger does
not record raw paths, queries, headers or bodies. Unmatched paths are reported
as `unmatched`. Supply a UUID in `x-request-id` to correlate an existing request;
missing or invalid values are replaced. Every response echoes `x-request-id`.
Authorization, Cookie, `x-aidash-csrf` and Set-Cookie headers are also marked
sensitive for compatible diagnostic output. This does not redact arbitrary
application logs. Existing OIDC/session validation and CSRF policy remain in
force; native request adapters parse bearer and cookie credentials.

Private API, federation and auth route groups apply `Cache-Control: no-store` and
`Referrer-Policy: no-referrer` outside their authentication/rate-limit layers,
including authentication and permission failures. Static assets and the public
OpenAPI document do not inherit this policy. CookieJar extracts cookies once per
handler and serializes response deltas; cookie names and security attributes
remain centrally defined.

Thread and conversation inputs share `ValidatedJson<T>`, backed by Reinhardt
JSON extraction and validators. Blank title/goal fields return 400 with a JSON `error` containing
sorted field names, never submitted values. JSON extraction failures retain their
400/413/415/422 status with the generic JSON error `invalid JSON request`.
Outer HTTP body-limit rejection still uses its middleware response. Storage and
authorization validation remain in place for non-HTTP callers.

Semantic search has a separate process-wide two-request concurrency layer shared
across router instances. A third search waits for a slot; this layer does not
load-shed. The outer HTTP response-start deadline still applies while waiting.

## SSE and execution

SSE admission holds a separate permit until its body completes or is dropped,
including a body that has never been polled. HTTP concurrency permits are released
when headers are returned. The response-start timeout therefore does not cut off
an established stream. Existing 15-second heartbeats, live authorization checks,
and `Last-Event-ID` replay behavior are preserved. Backpressure does not create
unbounded buffered event queues. The Run inference stream
(`/api/executions/{run}/inference/stream`) uses the same SSE admission permit,
heartbeat, per-frame authorization and backpressure close, so the
`aidash_sse_*` series below also cover it.

Worker slots and Step Admission, durable leases, inference timeouts, cancellation,
retry rules and execution budgets remain independent of HTTP admission.

## Telemetry export

Traces, logs and metrics leave over OTLP (ADR 0195). Nothing is exported unless
`OTEL_EXPORTER_OTLP_ENDPOINT` is set; stderr text logs always stay. The standard
`OTEL_*` variables apply (`OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`,
`OTEL_EXPORTER_OTLP_PROTOCOL`, `OTEL_METRIC_EXPORT_INTERVAL`).
`OTEL_TRACES_SAMPLER_ARG` sets the parent-based trace sampling ratio (default
`1.0`). There is no `/metrics` listener; Prometheus reads the series from the
Collector's Prometheus export.

When Aidash installs its own recorder without a metrics exporter, it skips
periodic pool, outage and Runner capacity sampling. An embedding host that
installs its own recorder first still receives these samples.

Each inbound request runs in a span that carries `request_id`, the
`X-Request-Id` the response returns. Calls to the Runner send W3C
`traceparent`, and the Runner's `runner_request` log lines carry the same
`trace_id`.

Reinhardt Gateway retains the existing series:

- `axum_http_requests_total{method,endpoint,status}`
- `axum_http_requests_duration_seconds{method,endpoint,status}`
- `axum_http_requests_pending{method,endpoint}`

Endpoint labels come from the registered Reinhardt route metadata, with a fixed
`unmatched` fallback. Duration measures time until response headers. Pending
requests include active response bodies and release on completion, error or drop,
including bodies never polled. File responses retain their ranges and stream in
bounded chunks. Method labels use the standard HTTP methods or `UNKNOWN` for a
custom method. The `axum_` prefix is retained for dashboard compatibility; these
series are emitted by Reinhardt middleware. No user, tenant,
run, request or arbitrary path values are added as labels. Pending HTTP metrics
include the response-body lifecycle; use the SSE gauge to distinguish
long-lived streams from response-future concurrency.

Aidash additionally emits:

- `aidash_authority_change_refusals_total`: Authority Changes refused after waiting for running work. A warning names the Tenant and how long the oldest holder of a policy lock had run.
- `aidash_authority_change_wait_seconds`: how long an Authority Change waited for its locks.
- `aidash_authority_change_entrance_wait_seconds`: how long new work waited behind an Authority Change.
- `aidash_sse_connections`: live accepted SSE bodies.
- `aidash_sse_disconnects_total`: bodies completed or dropped, including normal closes.
- `aidash_worker_active_steps`: leased steps currently handled by this process.
- `aidash_worker_steps_total{outcome="success|error"}`: completed step attempts, not terminal tasks.
- `aidash_worker_retries_total`: persisted worker retry transitions.
- `aidash_background_service_failures_total{service}`: failed passes of the capability, transaction recovery and generation loops, plus rows the `capabilities.references` loop skipped because it could not read them. The loop keeps running, so alert on a steady rise. Other background services log their failures and do not count here.
- `aidash_background_service_pass_age_seconds{service}`: how long the current pass of those loops, and of the `retention` service, has been running, once it passes 30 s, and 0 otherwise. A `retention` pass is one tick of its per-minute loop, which also runs the hourly Tenant and Node purges, so a stalled purge shows here. A value that keeps climbing past 300 means a stuck pass; the log repeats it every 5 minutes and nothing cancels it (ADR 0113).
- `aidash_worker_crash_loop_failures_total`: Runs handed to failure delivery after three consecutive Lease Recoveries of one step.
- `aidash_worker_lease_reclaims_total`: leases a worker renewed after they had expired, because nobody took the Run in the meantime, as after a database outage. These Runs are not charged a Lease Recovery (ADR 0123).
- `aidash_model_response_headers_seconds`: successful HTTP transport time until model response headers, not first-token latency.
- `aidash_model_tokens_total{direction="input|output|input_cached_read|input_cached_write",family="anthropic|openai|google|deepseek|other"}`: provider-reported usage from successfully parsed model responses, streamed or not. Cached reads and writes are breakdowns of `input`, not additional tokens. `family` is the model ID's vendor, bounded so Tenant input never becomes a label.
- `aidash_inference_first_delta_seconds`: time from the provider call to the first progress item offered by a streamed response. This is the first-token proxy.
- `aidash_inference_accepted_seconds`: time from the provider call to the durable Accepted Response.
- `aidash_inference_interruptions_total{reason}`: Inference Attempts closed without an Accepted Response. `reason` is `correction` for a discarded attempt, or `cancelled`, `lease_lost`, `stall`, `stream_error` or `revoked`. The harness counts the outcomes it writes; the server counts the orphaned and stale attempts it closes itself.
- `aidash_inference_progress_coalesced_total`: progress items merged or dropped because the worker's bounded progress buffer was full. Inference never waits for progress delivery.
- `aidash_background_service_failures_total{service}` with `service` set to `preview gateway`, `egress gateway`, `api listener`, `probe listener` or `metrics listener` counts failed accept attempts, usually because the process ran out of file descriptors. Each retry counts as a separate attempt. Listeners ordinarily wait one second between attempts. The Egress gateway waits 100 ms after `EMFILE` and also increments `aidash_egress_accept_emfile_total`. A TCP probe can stay green during a shortage. The HTTP probe listener's `/live` requests time out until it can accept connections again. Kubernetes restarts the Pod when consecutive failures reach the liveness threshold. The metrics listener can be scraped again once descriptors become available. A standalone `preview-gateway` reports through its log when failures start, once a minute while they continue, and on recovery.

An `execution.lease_recovery_claimed` event records the Run, its Lease Recovery count,
and whether its next step is isolated before that step starts. An `execution.crash_loop`
event records the count when a Crash Loop Failure enters failure delivery.

A prompt cache that stops working fails silently: requests succeed and the bill
rises. Watch the read share per provider, and writes that approach all of `input`:

```promql
sum by (family) (rate(aidash_model_tokens_total{direction="input_cached_read"}[1h]))
  / sum by (family) (rate(aidash_model_tokens_total{direction="input"}[1h]))

sum by (family) (rate(aidash_model_tokens_total{direction="input_cached_write"}[1h]))
  / sum by (family) (rate(aidash_model_tokens_total{direction="input"}[1h]))
```

A healthy Run reads most of its input and writes little more than each step's
growth, so a read share near zero or a write share above 0.5 on a route that caches
needs a look. Agents with caching off are expected to read little.

These counters are operational observations, not billing records. A direction
receives a sample only when the provider reported that value; missing usage is
absent, not zero. Failed/unparseable provider responses are not counted as known
usage. Durable backlog and terminal task state remain in the database and are not
represented by the active-step gauge. OpenTelemetry propagation and distributed
traces are deferred to a separate change.

## Verification

```sh
cargo test -p aidash-server --lib http::observability::tests
cargo test -p aidash-server --test startup --test http_protection --test dashboard_oidc --test authorization --test channel_threads --test semantic
```

Integration tests use disposable Reinhardt Testcontainers fixtures. The `startup`
target runs the actual management binary and checks HTTP labels and sanitized
logs through its native listener. The `http_protection` target checks overload,
rate limits, authentication, SSE reconnection and body contracts; its in-process
body checks complement native precollection transport tests. Bruno additionally
exercises every registered endpoint against actual processes.
