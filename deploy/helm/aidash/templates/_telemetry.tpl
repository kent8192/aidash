{{- /* OpenTelemetry wiring (#1428, ADR: telemetry leaves through vendor-neutral
OTLP). The application exports traces, logs and metrics with OTLP over
HTTP/protobuf when OTEL_EXPORTER_OTLP_ENDPOINT is set, and nothing otherwise. */ -}}

{{- /* The Collector's in-cluster OTLP/HTTP URL. */ -}}
{{- define "aidash.collectorName" -}}
{{- printf "%s-otel-collector" .Release.Name -}}
{{- end -}}

{{- /* The OTLP/HTTP endpoint for workloads: the in-chart Collector when enabled,
else telemetry.otlpEndpoint, else empty (nothing is exported). */ -}}
{{- define "aidash.otlpEndpoint" -}}
{{- if .Values.otelCollector.enabled -}}
{{- if .Values.telemetry.otlpEndpoint -}}
{{- fail "telemetry.otlpEndpoint and otelCollector.enabled are mutually exclusive: the in-chart Collector is the endpoint" -}}
{{- end -}}
{{- printf "http://%s.%s.svc:4318" (include "aidash.collectorName" .) .Release.Namespace -}}
{{- else -}}
{{- .Values.telemetry.otlpEndpoint | default "" -}}
{{- end -}}
{{- end -}}

{{- /* Container env for one workload. Arguments: root context, service name,
and the metric export interval override ("" keeps the application default). */ -}}
{{- define "aidash.telemetryEnv" -}}
{{- $root := .root -}}
{{- $endpoint := include "aidash.otlpEndpoint" $root -}}
- name: AIDASH_POD_NAME
  valueFrom: { fieldRef: { fieldPath: metadata.name } }
- name: AIDASH_POD_NAMESPACE
  valueFrom: { fieldRef: { fieldPath: metadata.namespace } }
- { name: OTEL_SERVICE_NAME, value: {{ .service | quote }} }
- { name: OTEL_RESOURCE_ATTRIBUTES, value: "k8s.namespace.name=$(AIDASH_POD_NAMESPACE),k8s.pod.name=$(AIDASH_POD_NAME),service.instance.id=$(AIDASH_POD_NAME)" }
{{- if $endpoint }}
- { name: OTEL_EXPORTER_OTLP_ENDPOINT, value: {{ $endpoint | quote }} }
{{- if ne (toString $root.Values.telemetry.traceSampleRatio) "" }}
- { name: OTEL_TRACES_SAMPLER_ARG, value: {{ $root.Values.telemetry.traceSampleRatio | toString | quote }} }
{{- end }}
{{- with .metricExportIntervalMs }}
- { name: OTEL_METRIC_EXPORT_INTERVAL, value: {{ . | toString | quote }} }
{{- end }}
{{- end }}
{{- end -}}

{{- /* The Collector configuration. Every enabled exporter joins every pipeline it
supports; a pipeline left without one gets the debug exporter, which the
Collector requires to start. */ -}}
{{- define "aidash.collectorConfig" -}}
{{- $c := .Values.otelCollector -}}
{{- $x := $c.exporters -}}
{{- $exporters := dict -}}
{{- $signalExporters := list -}}
{{- if $x.otlphttp.enabled -}}
{{- $_ := required "otelCollector.exporters.otlphttp.endpoint is required when the otlphttp exporter is enabled" $x.otlphttp.endpoint -}}
{{- $_ := set $exporters "otlphttp" (dict "endpoint" $x.otlphttp.endpoint "headers" $x.otlphttp.headers) -}}
{{- $signalExporters = append $signalExporters "otlphttp" -}}
{{- end -}}
{{- if $x.googlecloud.enabled -}}
{{- $gc := dict "log" (dict "default_log_name" "aidash") -}}
{{- with $x.googlecloud.project -}}{{- $_ := set $gc "project" . -}}{{- end -}}
{{- $_ := set $exporters "googlecloud" $gc -}}
{{- $signalExporters = append $signalExporters "googlecloud" -}}
{{- end -}}
{{- $metricExporters := $signalExporters -}}
{{- if $x.prometheus.enabled -}}
{{- $_ := set $exporters "prometheus" (dict "endpoint" (printf "0.0.0.0:%d" (int $c.prometheusPort)) "metric_expiration" $x.prometheus.metricExpiration "resource_to_telemetry_conversion" (dict "enabled" true)) -}}
{{- $metricExporters = append $metricExporters "prometheus" -}}
{{- end -}}
{{- if not $signalExporters -}}{{- $signalExporters = list "debug" -}}{{- end -}}
{{- if not $metricExporters -}}{{- $metricExporters = list "debug" -}}{{- end -}}
{{- if or (has "debug" $signalExporters) (has "debug" $metricExporters) -}}
{{- $_ := set $exporters "debug" (dict "verbosity" "basic") -}}
{{- end -}}
{{- $processors := list "memory_limiter" "resourcedetection" "batch" -}}
{{- $pipeline := dict "receivers" (list "otlp") "processors" $processors -}}
{{- $config := dict
  "extensions" (dict "health_check" (dict "endpoint" "0.0.0.0:13133"))
  "receivers" (dict "otlp" (dict "protocols" (dict "grpc" (dict "endpoint" "0.0.0.0:4317") "http" (dict "endpoint" "0.0.0.0:4318"))))
  "processors" (dict
    "memory_limiter" (dict "check_interval" "1s" "limit_percentage" 80 "spike_limit_percentage" 25)
    "resourcedetection" (dict "detectors" $c.resourceDetectors "override" false)
    "batch" (dict))
  "exporters" $exporters
  "service" (dict
    "extensions" (list "health_check")
    "pipelines" (dict
      "traces" (merge (dict "exporters" $signalExporters) $pipeline)
      "logs" (merge (dict "exporters" $signalExporters) $pipeline)
      "metrics" (merge (dict "exporters" $metricExporters) $pipeline))) -}}
{{- toYaml $config -}}
{{- end -}}
