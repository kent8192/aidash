---
status: accepted
---

# 0195. Telemetry leaves through OTLP

Decided on 2026-12-09 in the #1428 grilling (decisions 7 to 13). Amends [ADR 0193](deprecated/0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md) where it relies on the worker `/metrics` listener.

The OCR benchmark rig needed hours of code reading to find which Runner call was failing. Each part kept its own clues. The server logged a flattened error string with no route, Task or generation. The Runner logged no requests at all. Nothing tied a server request to the Runner work it caused.

## Decisions

- **Traces, logs and metrics leave through vendor-neutral OTLP over HTTP.** `OTEL_EXPORTER_OTLP_ENDPOINT` chooses the destination. When it is unset, nothing is exported. The other standard `OTEL_*` variables name the service and its resource attributes and set the metric interval. Stderr text logs stay for `kubectl logs` and local runs.
- **The Prometheus `/metrics` listener is removed** from the server, the worker and the Egress gateway. The Helm chart can run an OpenTelemetry Collector that receives OTLP and forwards it to the Deployment's destination: a generic OTLP endpoint, or Google Cloud for staging. The same Collector exposes metrics to Prometheus, so the chart's `PrometheusRule` alerts and the worker HPA keep their series. Local compose runs `grafana/otel-lgtm`.
- **Inside Aidash, W3C `traceparent` carries the trace; toward clients, `X-Request-Id` names the request.**
  - The server sends `traceparent` on every Runner call, and the Runner writes the trace id on its request line.
  - An inbound request continues the caller's `traceparent` and records its `x-request-id` on the span.
  - Worker steps and periodic loops start their own root traces.
- **A tracer provider is always installed**, so trace ids exist for correlation even when nothing is exported. Sampling is parent-based, with the ratio set by `OTEL_TRACES_SAMPLER_ARG` (1.0 by default). Tail sampling, if ever needed, is Collector configuration.
- **Only the server and integrations crates use OpenTelemetry.** Domain, application and harness keep plain `tracing`; the subscriber installed by the server bridges their spans and events.
- **Repeated warnings are keyed.** A periodic loop logs a failure in full the first time its key (stage and subject) is seen, then one count line a minute. A key is forgotten after an hour without a repeat. A stage that recovers logs one line.

## Considered options

- **Keep Prometheus scraping and add OTLP only for traces.** Metrics would have kept two paths, and the HPA, the alerts and the tests would have depended on a listener in every Pod.
- **Export to Cloud Trace directly.** That ties self-hosted Deployments to Google Cloud. The Collector keeps the destination a Deployment setting.
- **Use Reinhardt's `RequestIdMiddleware` and `TracingMiddleware`.** The request-id middleware echoes any client value, and the tracing middleware uses its own headers and an in-memory store rather than W3C Trace Context. The improvements are filed as kent8192/reinhardt-web#6941. Until then, Aidash keeps its UUID-only `x-request-id`.
- **Add the OpenTelemetry SDK to the Python Runner.** The Runner is to be rewritten in Rust (#1429). Until then, it parses `traceparent` with the standard library and logs the trace id; it exports no spans.

## Consequences

- Without a Collector or another OTLP endpoint, a Deployment has stderr logs only. Its HPA and alerts get no metrics.
- Tests that read process metrics run a small OTLP receiver instead of scraping `/metrics`.
