{{- define "aidash.sandboxNamespace" -}}
{{- .Values.execution.sandboxNamespace | default (printf "%s-sandbox" .Release.Name) -}}
{{- end -}}

{{- define "aidash.runtimeClassName" -}}
{{- .Values.execution.runtimeClass.name | default (printf "%s-runsc" .Release.Name) -}}
{{- end -}}

{{- define "aidash.capabilityBlobStorage" -}}
{{- $storage := .Values.capabilities.storage | default dict -}}
{{- $type := $storage.type | default "" -}}
{{- $bucket := $storage.bucket | default "" -}}
{{- if and $type (not $bucket) -}}{{ fail "capabilities.storage.bucket is required when capabilities.storage.type is set" }}{{- end -}}
{{- if and $bucket (not $type) -}}{{ fail "capabilities.storage.type must be gcs or s3 when capabilities.storage.bucket is set" }}{{- end -}}
{{- if $bucket -}}
{{- if or (contains "/" $bucket) (ne (trim $bucket) $bucket) -}}{{ fail "capabilities.storage.bucket must be a plain bucket name without slashes or whitespace" }}{{- end -}}
{{- toJson (dict "type" $type "bucket" $bucket) -}}
{{- end -}}
{{- end -}}

{{- define "aidash.inspectionSettings" -}}
{{- $i := .Values.execution.inspection -}}
{{- if $i.enabled -}}
{{- if ge (int $i.reservedSlots) (int $i.slots) -}}{{ fail "execution.inspection.reservedSlots must be less than execution.inspection.slots" }}{{- end -}}
{{- $endpoint := printf "https://inspector.%s.workload.aidash.internal:8951" .Values.workloadCertificates.cell -}}
{{- if eq $i.provider "http" -}}
{{- if not (regexMatch "^https://[^[:space:]]+$" (toString $i.endpoint)) -}}{{ fail "execution.inspection.endpoint must be an https:// URL when provider is http" }}{{- end -}}
{{- $endpoint = $i.endpoint -}}
{{- end -}}
{{- toJson (dict
  "provider" $i.provider
  "endpoint" $endpoint
  "reserved_slots" (int $i.reservedSlots)
  "recheck_hours" (int $i.recheckHours)
  "dormant_days" (int $i.dormantDays)
  "retirement_grace_days" (int $i.retirementGraceDays)
  "limits" (dict
    "registrations_per_month" (int $i.limits.registrationsPerMonth)
    "bytes_per_month" (int64 $i.limits.bytesPerMonth)
    "concurrent" (int $i.limits.concurrent))) -}}
{{- end -}}
{{- end -}}

{{- /* The application's capability profile (Rust `Profile`, deny_unknown_fields).
It shares the Runner's guest limits; host_tasks is Runner-only. Operation and
install limits may not exceed maximum_seconds. */ -}}
{{- define "aidash.capabilityProfile" -}}
{{- $e := .Values.execution -}}
{{- $blobJson := include "aidash.capabilityBlobStorage" . -}}
{{- $inspectionJson := include "aidash.inspectionSettings" . -}}
{{- if $e.runner.enabled -}}
{{- if not $blobJson -}}{{ fail "execution.runner requires capabilities.storage.type (gcs or s3) and capabilities.storage.bucket: Kubernetes deployments store capability objects in Object Storage (ADR 0276)" }}{{- end -}}
{{- $maximum := int $e.limits.maximum_seconds -}}
{{- $runner := dict "endpoint" (printf "https://runner.%s.workload.aidash.internal:8949" .Values.workloadCertificates.cell) "image" $e.sandboxImage "runtime_class" (include "aidash.runtimeClassName" .) "namespace" (include "aidash.sandboxNamespace" .) "runtime" ($e.runtime | default "gvisor") "accelerators" ($e.accelerators | default (list)) -}}
{{- range $variant, $ref := $e.sandboxImages -}}
{{- if not (has $variant (list "base" "office" "browser" "data-science")) -}}{{ fail "Unknown sandbox image variant" }}{{- end -}}
{{- if not (regexMatch "^[^@[:space:]]+@sha256:[0-9a-f]{64}$" $ref) -}}{{ fail "execution.sandboxImages must contain digest-pinned references" }}{{- end -}}
{{- end -}}
{{- with $e.sandboxImages -}}{{- $_ := set $runner "images" . -}}{{- end -}}
{{- with $e.externalAgentImage -}}
{{- if not (regexMatch "^[^@[:space:]]+@sha256:[0-9a-f]{64}$" .) -}}{{ fail "execution.externalAgentImage must be a digest-pinned reference" }}{{- end -}}
{{- $_ := set $runner "external_agent_image" . -}}
{{- end -}}
{{- with $e.customImages -}}
{{- $ci := dict -}}
{{- if hasKey . "enabled" -}}{{- $_ := set $ci "enabled" .enabled -}}{{- end -}}
{{- with .inspectorEndpoint -}}{{- $_ := set $ci "inspector_endpoint" . -}}{{- end -}}
{{- with .inspectorTokenEnv -}}{{- $_ := set $ci "inspector_token_env" . -}}{{- end -}}
{{- with .registryPushUrl -}}{{- $_ := set $ci "registry_push_url" . -}}{{- end -}}
{{- with .registryPullPrefix -}}{{- $_ := set $ci "registry_pull_prefix" . -}}{{- end -}}
{{- with .registryUsername -}}{{- $_ := set $ci "registry_username" . -}}{{- end -}}
{{- with .registryPasswordEnv -}}{{- $_ := set $ci "registry_password_env" . -}}{{- end -}}
{{- if hasKey . "storageQuotaBytes" -}}{{- $_ := set $ci "storage_quota_bytes" (int .storageQuotaBytes) -}}{{- end -}}
{{- if hasKey . "maxImageBytes" -}}{{- $_ := set $ci "max_image_bytes" (int .maxImageBytes) -}}{{- end -}}
{{- if hasKey . "retirementGraceDays" -}}{{- $_ := set $ci "retirement_grace_days" (int .retirementGraceDays) -}}{{- end -}}
{{- if hasKey . "dormantDays" -}}{{- $_ := set $ci "dormant_days" (int .dormantDays) -}}{{- end -}}
{{- if hasKey . "recheckHours" -}}{{- $_ := set $ci "recheck_hours" (int .recheckHours) -}}{{- end -}}
{{- if hasKey . "registrationsPerMonth" -}}{{- $_ := set $ci "registrations_per_month" (int .registrationsPerMonth) -}}{{- end -}}
{{- if hasKey . "bytesPerMonth" -}}{{- $_ := set $ci "bytes_per_month" (int .bytesPerMonth) -}}{{- end -}}
{{- if hasKey . "concurrentInspections" -}}{{- $_ := set $ci "concurrent_inspections" (int .concurrentInspections) -}}{{- end -}}
{{- with .allowedArchitectures -}}{{- $_ := set $ci "allowed_architectures" . -}}{{- end -}}
{{- if $ci -}}{{- $_ := set $runner "custom_images" $ci -}}{{- end -}}
{{- end -}}
{{- with $e.runner.externalAgentJobs -}}
{{- if .enabled -}}
{{- if not $e.pods.enabled -}}{{ fail "execution.runner.externalAgentJobs.enabled requires execution.pods.enabled because External Agent turns run inside Execution Pods (ADR 0295)" }}{{- end -}}
{{- $_ := set $runner "external_agent_jobs" true -}}
{{- $_ := set $runner "acp_control_url" (.controlEndpoint | default (printf "http://%s-backend.%s.svc:8080" $.Release.Name $.Release.Namespace)) -}}
{{- end -}}
{{- end -}}
{{- $profile := dict "admission" true "blob_storage" ($blobJson | fromJson) "operation_seconds" (min 120 $maximum) "runner" $runner -}}
{{- if $inspectionJson -}}{{- $_ := set $profile "inspection" ($inspectionJson | fromJson) -}}{{- end -}}
{{- if $e.egress.enabled -}}
{{- $_ := set $profile "egress" (include "aidash.egressSettings" . | fromJson) -}}
{{- else if $e.runner.externalAgentJobs.enabled -}}
{{- $externalGateway := include "aidash.externalAgentGateway" . | fromJson -}}
{{- $_ := set $profile "egress" (dict "endpoint" $externalGateway.gateway_origin) -}}
{{- end -}}
{{- if .Values.preview.enabled -}}{{- $_ := set $profile "preview_port" (int .Values.preview.podPort) -}}{{- $_ := set $profile "preview_maximum_seconds" (int .Values.preview.limits.absolute_seconds) -}}{{- end -}}
{{- toJson (mergeOverwrite (omit (deepCopy $e.limits) "host_tasks") $profile) -}}
{{- else if or $blobJson $inspectionJson -}}
{{- $profile := dict "admission" false -}}
{{- if $blobJson -}}{{- $_ := set $profile "blob_storage" ($blobJson | fromJson) -}}{{- end -}}
{{- if $inspectionJson -}}{{- $_ := set $profile "inspection" ($inspectionJson | fromJson) -}}{{- end -}}
{{- toJson $profile -}}
{{- end -}}
{{- end -}}

{{- /* Managed Provider Credential descriptor, validated as the GCP host did. */ -}}
{{- define "aidash.providerCredentials" -}}
{{- $d := .Values.providerCredentials.settings -}}
{{- if eq (toJson $d) `"postgres"` -}}
{{- $d = dict "fingerprint_key" (dict "env" "AIDASH_PROVIDER_FINGERPRINT_KEY") "store" (dict "kind" "postgres" "master_key" (dict "env" "AIDASH_PROVIDER_STORE_MASTER_KEY")) "broker" nil "tenant_secret_broker" nil -}}
{{- end -}}
{{- $invalid := "providerCredentials.settings must be a managed Provider Credential descriptor {fingerprint_key, store, broker, tenant_secret_broker}" -}}
{{- if or (not (kindIs "map" $d)) (ne (keys $d | sortAlpha | join ",") "broker,fingerprint_key,store,tenant_secret_broker") -}}{{ fail $invalid }}{{- end -}}
{{- $store := $d.store -}}
{{- if not (kindIs "invalid" $store) -}}
{{- if and (kindIs "map" $store) (eq (toJson $store.kind) "\"postgres\"") -}}
{{- if or (ne (keys $store | sortAlpha | join ",") "kind,master_key") (ne (toJson $store.master_key) (toJson (dict "env" "AIDASH_PROVIDER_STORE_MASTER_KEY"))) -}}{{ fail "providerCredentials.settings.store must reference AIDASH_PROVIDER_STORE_MASTER_KEY for a PostgreSQL Store" }}{{- end -}}
{{- range $role := list "server" "worker" -}}
{{- if not (or (index $.Values $role).existingSecret $.Values.existingSecret) -}}{{ fail (printf "the PostgreSQL Store needs %s.existingSecret or existingSecret referencing a Secret with AIDASH_PROVIDER_STORE_MASTER_KEY and AIDASH_PROVIDER_FINGERPRINT_KEY" $role) }}{{- end -}}
{{- end -}}
{{- if not (kindIs "invalid" $d.broker) -}}{{ fail "A PostgreSQL Store cannot configure a Credential Broker" }}{{- end -}}
{{- if not (kindIs "invalid" $d.tenant_secret_broker) -}}{{ fail "A PostgreSQL Store cannot configure a Tenant Secret Broker" }}{{- end -}}
{{- else -}}
{{- if or (not (kindIs "map" $store)) (ne (keys $store | sortAlpha | join ",") "byok_project_id,environment_id,kind") (ne (toJson $store.kind) "\"secret_manager\"") (not (kindIs "string" $store.byok_project_id)) (not (kindIs "string" $store.environment_id)) -}}{{ fail "providerCredentials.settings.store must be a Secret Manager Store {kind, byok_project_id, environment_id}" }}{{- end -}}
{{- if or (not (regexMatch "^[a-z][a-z0-9-]{4,28}[a-z0-9]$" $store.byok_project_id)) (not (regexMatch "^(develop|test|pr-[1-9][0-9]*|production)$" $store.environment_id)) -}}{{ fail "providerCredentials.settings.store names an invalid BYOK project or Environment" }}{{- end -}}
{{- end -}}
{{- if ne (toJson $d.fingerprint_key) (toJson (dict "env" "AIDASH_PROVIDER_FINGERPRINT_KEY")) -}}{{ fail "providerCredentials.settings.fingerprint_key must reference AIDASH_PROVIDER_FINGERPRINT_KEY when a Store is managed" }}{{- end -}}
{{- else if not (kindIs "invalid" $d.fingerprint_key) -}}{{ fail $invalid }}
{{- end -}}
{{- $broker := $d.broker -}}
{{- if not (kindIs "invalid" $broker) -}}
{{- if or (kindIs "invalid" $store) (not (kindIs "map" $broker)) (ne (keys $broker | sortAlpha | join ",") "audience,endpoint,issuer,kid,service_account") -}}{{ fail "providerCredentials.settings.broker requires a managed Store and exactly {endpoint, issuer, audience, kid, service_account}" }}{{- end -}}
{{- range $key, $value := $broker -}}
{{- if or (not (kindIs "string" $value)) (not $value) -}}{{ fail (printf "providerCredentials.settings.broker.%s must be a non-empty string" $key) }}{{- end -}}
{{- end -}}
{{- if ne $broker.audience $store.environment_id -}}{{ fail "providerCredentials.settings.broker.audience must be the Store's Environment" }}{{- end -}}
{{- end -}}
{{- $tenant := $d.tenant_secret_broker -}}
{{- if not (kindIs "invalid" $tenant) -}}
{{- if or (kindIs "invalid" $store) (not (kindIs "map" $tenant)) (ne (keys $tenant | sortAlpha | join ",") "audience,endpoint,issuer,kid,service_account") -}}{{ fail "providerCredentials.settings.tenant_secret_broker requires a managed Store and exactly {endpoint, issuer, audience, kid, service_account}" }}{{- end -}}
{{- range $key, $value := $tenant -}}
{{- if or (not (kindIs "string" $value)) (not $value) -}}{{ fail (printf "providerCredentials.settings.tenant_secret_broker.%s must be a non-empty string" $key) }}{{- end -}}
{{- end -}}
{{- if ne $tenant.audience (printf "%s-tsec" $store.environment_id) -}}{{ fail "providerCredentials.settings.tenant_secret_broker.audience must be the Store's Environment with a -tsec suffix" }}{{- end -}}
{{- else if or (not (kindIs "invalid" $broker)) (and (not (kindIs "invalid" $store)) (eq (toJson $store.kind) "\"secret_manager\"") .Values.execution.egress.enabled) -}}{{ fail "Cloud and Dedicated Secret Manager stores require providerCredentials.settings.tenant_secret_broker when a broker is configured or egress is enabled" }}{{- end -}}
{{- toJson (dict "provider_credentials" $d) -}}
{{- end -}}

{{- /* Managed public GCIP fragment, validated as the GCP host did. */ -}}
{{- define "aidash.gcip" -}}
{{- $s := .Values.gcip.settings -}}
{{- if or (not (kindIs "map" $s)) (ne (keys $s | join ",") "dashboard") (not (kindIs "map" $s.dashboard)) (ne (keys $s.dashboard | join ",") "gcip") (not (kindIs "map" $s.dashboard.gcip)) -}}{{ fail "gcip.settings must select GCIP only: {dashboard: {gcip: {...}}}" }}{{- end -}}
{{- $g := $s.dashboard.gcip -}}
{{- $allowed := list "project_id" "web_api_key" "public_origin" "shared_pool" "tenant_bindings" "providers" "password_sign_up" "sign_in_domains" "mfa_mandatory" "auth_helper" "session_absolute_seconds" "session_idle_seconds" -}}
{{- range $key := keys $g -}}
{{- if not (has $key $allowed) -}}{{ fail (printf "gcip.settings.dashboard.gcip.%s is not a managed GCIP setting" $key) }}{{- end -}}
{{- end -}}
{{- if and (hasKey $g "auth_helper") (not (has $g.auth_helper (list "firebase" "public_origin"))) -}}{{ fail "gcip.settings auth_helper must be firebase or public_origin" }}{{- end -}}
{{- if or (not (kindIs "string" $g.project_id)) (not $g.project_id) (not (kindIs "string" $g.web_api_key)) (not (trim $g.web_api_key)) (not (kindIs "map" $g.tenant_bindings)) -}}{{ fail "gcip.settings needs project_id, web_api_key and tenant_bindings" }}{{- end -}}
{{- if or (not .Values.deployment.endpoint) (ne (toJson $g.public_origin) (toJson .Values.deployment.endpoint)) -}}{{ fail "gcip.settings public_origin must equal deployment.endpoint" }}{{- end -}}
{{- toJson $s -}}
{{- end -}}

{{- define "aidash.egressSelector" -}}
{{- toJson (dict "app.kubernetes.io/instance" .Release.Name "app.kubernetes.io/component" "egress") -}}
{{- end -}}

{{- define "aidash.egressTenantGroups" -}}
{{- $assignments := dict -}}
{{- $used := dict .Values.execution.egress.clusterIP true -}}
{{- range $name, $group := .Values.execution.egress.ipGroups -}}
  {{- if or (eq $name "shared") (not (regexMatch "^[a-z][a-z0-9-]{0,38}[a-z0-9]$" $name)) -}}
    {{- fail "an Egress IP group name must be a DNS label of 2 to 40 characters other than shared" -}}
  {{- end -}}
  {{- if or (not (regexMatch "^[0-9]+\\.[0-9]+\\.[0-9]+\\.[0-9]+$" $group.clusterIP)) (hasKey $used $group.clusterIP) -}}
    {{- fail (printf "Egress IP group %s must have a unique reserved IPv4 Service IP" $name) -}}
  {{- end -}}
  {{- $_ := set $used $group.clusterIP true -}}
  {{- range $tenant := $group.tenants -}}
    {{- if or (not (trim $tenant)) (hasKey $assignments $tenant) -}}
      {{- fail "each Tenant must occur in exactly one configured Egress IP group" -}}
    {{- end -}}
    {{- $_ := set $assignments $tenant $name -}}
  {{- end -}}
{{- end -}}
{{- toJson $assignments -}}
{{- end -}}

{{- define "aidash.egressSettings" -}}
{{- $e := .Values.execution.egress -}}
{{- if not (regexMatch "^[0-9]+\\.[0-9]+\\.[0-9]+\\.[0-9]+$" $e.clusterIP) -}}{{ fail "execution.egress.clusterIP must be a reserved internal IPv4 Service IP" }}{{- end -}}
{{- if not .Values.execution.runner.enabled -}}{{ fail "execution.egress requires execution.runner.enabled" }}{{- end -}}
{{- $tenantGroups := include "aidash.egressTenantGroups" . | fromJson -}}
{{- $tenantEndpoints := dict -}}
{{- range $name, $group := $e.ipGroups -}}
  {{- $groupEndpoint := printf "http://%s:%d" $group.clusterIP (int $e.port) -}}
  {{- range $tenant := $group.tenants -}}
    {{- $_ := set $tenantEndpoints $tenant $groupEndpoint -}}
  {{- end -}}
{{- end -}}
{{- toJson (dict "listen" (printf "0.0.0.0:%d" (int $e.port)) "namespace" .Release.Namespace
  "pod_selector" (include "aidash.egressSelector" . | fromJson) "limits" $e.limits
  "in_process" false "memory_limit_bytes" 2147483648
  "endpoint" (printf "http://%s:%d" $e.clusterIP (int $e.port))
  "tenant_endpoints" $tenantEndpoints
  "tenant_groups" $tenantGroups) -}}
{{- end -}}

{{- /* Resolve the Egress gateway endpoint used by External Agent turns (from execution.egress
or explicit externalAgentJobs.gateway* overrides) so both Runner and Server profiles match
(ADR 0295 OA6, M2). */ -}}
{{- define "aidash.externalAgentGateway" -}}
{{- $e := .Values.execution -}}
{{- $acp := $e.runner.externalAgentJobs -}}
{{- $gatewayPort := int ($acp.gatewayPort | default 0) -}}
{{- if not (or $e.egress.enabled $acp.gatewayIP (gt $gatewayPort 0) $acp.gatewayOrigin) -}}
  {{- fail "execution.runner.externalAgentJobs.enabled requires an Egress gateway (execution.egress.enabled or gatewayIP/gatewayOrigin)" -}}
{{- end -}}
{{- $builtinOrigin := "" -}}
{{- if $e.egress.enabled -}}
  {{- $builtinOrigin = printf "http://%s:%d" $e.egress.clusterIP (int $e.egress.port) -}}
  {{- if and $acp.gatewayIP (ne $acp.gatewayIP $e.egress.clusterIP) -}}
    {{- fail "execution.runner.externalAgentJobs.gatewayIP conflicts with built-in execution.egress.clusterIP; disable execution.egress or remove the override so Server and Runner agree" -}}
  {{- end -}}
  {{- if and (gt $gatewayPort 0) (ne $gatewayPort (int $e.egress.port)) -}}
    {{- fail "execution.runner.externalAgentJobs.gatewayPort conflicts with built-in execution.egress.port; disable execution.egress or remove the override so Server and Runner agree" -}}
  {{- end -}}
  {{- if and $acp.gatewayOrigin (ne (trimSuffix "/" $acp.gatewayOrigin) $builtinOrigin) -}}
    {{- fail "execution.runner.externalAgentJobs.gatewayOrigin conflicts with built-in execution.egress endpoint; disable execution.egress or remove the override so Server and Runner agree" -}}
  {{- end -}}
{{- end -}}
{{- $gatewayIP := $acp.gatewayIP | default (ternary $e.egress.clusterIP "" $e.egress.enabled) -}}
{{- if not $gatewayIP -}}
  {{- fail "execution.runner.externalAgentJobs.gatewayIP is required when configuring external agent gateway without execution.egress.enabled" -}}
{{- end -}}
{{- if eq $gatewayPort 0 -}}
  {{- if $e.egress.enabled -}}
    {{- $gatewayPort = int $e.egress.port -}}
  {{- else -}}
    {{- fail "execution.runner.externalAgentJobs.gatewayPort is required when gatewayIP is set without execution.egress.enabled" -}}
  {{- end -}}
{{- end -}}
{{- $gatewayOrigin := $acp.gatewayOrigin -}}
{{- if not $gatewayOrigin -}}
  {{- if contains ":" $gatewayIP -}}
    {{- $gatewayOrigin = printf "http://[%s]:%d" $gatewayIP $gatewayPort -}}
  {{- else -}}
    {{- $gatewayOrigin = printf "http://%s:%d" $gatewayIP $gatewayPort -}}
  {{- end -}}
{{- end -}}
{{- toJson (dict "gateway_ip" $gatewayIP "gateway_port" $gatewayPort "gateway_origin" $gatewayOrigin) -}}
{{- end -}}
