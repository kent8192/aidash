{{- /* The kind of the disk-holding server, worker and Runner. GKE's Stateful HA
fails StatefulSets over to another zone (ADR 0067). */ -}}
{{- define "aidash.workloadKind" -}}
{{- $kind := .Values.workloadKind | default "Deployment" -}}
{{- if not (has $kind (list "Deployment" "StatefulSet")) -}}
{{- fail "workloadKind must be Deployment or StatefulSet" -}}
{{- end -}}
{{- if and .Values.highAvailability.enabled (ne $kind "StatefulSet") -}}
{{- fail "highAvailability requires workloadKind StatefulSet" -}}
{{- end -}}
{{- $kind -}}
{{- end -}}

{{- /* Rollout fields: a StatefulSet replaces its one Pod in place, which an RWO
claim needs; `deployment` holds the Deployment's own strategy. */ -}}
{{- define "aidash.workloadRollout" -}}
{{- if eq .kind "StatefulSet" -}}
serviceName: {{ .name }}
podManagementPolicy: Parallel
updateStrategy: { type: RollingUpdate }
{{- else -}}
{{ .deployment }}
{{- end -}}
{{- end -}}

{{- /* Stateful HA force-deletes a StatefulSet's Pod once its Cluster Node is
unreachable and force-attaches its regional disks on the node it moves to. */ -}}
{{- define "aidash.highAvailability" -}}
apiVersion: ha.gke.io/v1
kind: HighAvailabilityApplication
metadata:
  name: {{ .name }}
spec:
  resourceSelection:
    resourceKind: StatefulSet
  policy:
    storageSettings:
      requireRegionalStorage: true
    failoverSettings:
      forceDeleteStrategy: AfterNodeUnreachable
      afterNodeUnreachable:
        afterNodeUnreachableSeconds: {{ .seconds | int }}
{{- end -}}

{{- /* Count the maximum across every group, including the default shared one. */ -}}
{{- define "aidash.egressMaxReplicasPerGroup" -}}
10
{{- end -}}

{{- /* The standalone Preview Deployment runs one replica without an autoscaler. */ -}}
{{- define "aidash.previewReplicas" -}}
1
{{- end -}}

{{- /* Convert binary and decimal Kubernetes quantities to bytes. */ -}}
{{- define "aidash.quantityBytes" -}}
{{- $quantity := .value | toString -}}
{{- if not (regexMatch "^([0-9]+([.][0-9]*)?|[.][0-9]+)([eE][+-]?[0-9]+|[KMGTPE]i|[numkMGTPE])?$" $quantity) -}}
  {{- fail (printf "%s must be a positive Kubernetes %s quantity" .name (.resource | default "storage")) -}}
{{- end -}}
{{- $unit := regexFind "([KMGTPE]i|[numkMGTPE])$" $quantity -}}
{{- $scales := dict "Ki" 1024 "Mi" 1048576 "Gi" 1073741824 "Ti" 1099511627776 "Pi" 1125899906842624 "Ei" 1152921504606846976 "n" 0.000000001 "u" 0.000001 "m" 0.001 "k" 1000 "M" 1000000 "G" 1000000000 "T" 1000000000000 "P" 1000000000000000 "E" 1000000000000000000 -}}
{{- mulf (trimSuffix $unit $quantity | float64) (get $scales $unit | default 1) -}}
{{- end -}}

{{- /* ADR 0246. The Pod limit covers every disk emptyDir and container logs.
The server spools too: it renders WAV for uncached compressed audio when a Run
admits a message. Return the process budget as decimal bytes, or zero when
spooling is off. Takes the role name and its values. */ -}}
{{- define "aidash.spoolBytes" -}}
{{- $role := .role -}}
{{- $resources := .settings.resources -}}
{{- $requested := index $resources.requests "ephemeral-storage" -}}
{{- $maximum := index $resources.limits "ephemeral-storage" -}}
{{- $request := include "aidash.quantityBytes" (dict "name" (printf "%s.resources.requests.ephemeral-storage" $role) "value" $requested) | float64 -}}
{{- $limit := include "aidash.quantityBytes" (dict "name" (printf "%s.resources.limits.ephemeral-storage" $role) "value" $maximum) | float64 -}}
{{- if or (le $request 0.0) (gt $request $limit) -}}
  {{- fail (printf "%s ephemeral-storage request %v must be positive and at most the limit %v" $role $requested $maximum) -}}
{{- end -}}
{{- $spool := .settings.spool -}}
{{- $size := 0 -}}
{{- $budget := 0 -}}
{{- if $spool.enabled -}}
  {{- $size = include "aidash.quantityBytes" (dict "name" (printf "%s.spool.sizeLimit" $role) "value" $spool.sizeLimit) | float64 | int64 -}}
  {{- $budget = $spool.maxBytes | default $size | int64 -}}
  {{- if or (lt $budget 1) (gt $budget $size) -}}
    {{- fail (printf "%s.spool.maxBytes (%d) must be positive and fit within %s.spool.sizeLimit (%s)" $role $budget $role $spool.sizeLimit) -}}
  {{- end -}}
{{- end -}}
{{- /* The archive spool (ADR 0255 section 4) is a volume of the same Pod. */ -}}
{{- $archive := include "aidash.quantityBytes" (dict "name" (printf "%s.archiveSpool.sizeLimit" $role) "value" .settings.archiveSpool.sizeLimit) | float64 | int64 -}}
{{- if le $limit (addf $size $archive (mulf .tmpMiB 1048576)) -}}
  {{- fail (printf "%s.resources.limits.ephemeral-storage (%v) must leave room for logs beyond the spool (%d bytes), the archive spool (%d bytes) and /tmp (%dMi)" $role $maximum $size $archive .tmpMiB) -}}
{{- end -}}
{{- $budget -}}
{{- end -}}

{{- define "aidash.databaseMaxConnections" -}}
{{- $bytes := include "aidash.quantityBytes" (dict "name" "database.postgresMemoryLimit" "resource" "memory" "value" .Values.database.postgresMemoryLimit) | float64 -}}
{{- /* PostgreSQL's MB settings use MiB. */ -}}
{{- $memoryMiB := divf $bytes 1048576 -}}
{{- $sharedMiB := int .Values.database.sharedBuffersMiB -}}
{{- $backendMiB := int .Values.database.activeBackendMiB -}}
{{- if or (lt $sharedMiB 1) (lt $backendMiB 1) -}}
  {{- fail "database.sharedBuffersMiB and database.activeBackendMiB must be positive" -}}
{{- end -}}
{{- /* Leave 25% of the memory limit for PostgreSQL and workload variance. */ -}}
{{- $maxConnections := divf (subf (mulf $memoryMiB 0.75) $sharedMiB) $backendMiB | int -}}
{{- if lt $maxConnections 1 -}}
  {{- fail "PostgreSQL memory limit leaves no connections after shared_buffers and 25% headroom" -}}
{{- end -}}
{{- $maxConnections -}}
{{- end -}}

{{- define "aidash.workerMaxReplicas" -}}
{{- $replicas := int .Values.worker.replicas -}}
{{- if .Values.worker.autoscaling.enabled -}}
{{- $replicas = max $replicas (int .Values.worker.autoscaling.maxReplicas) -}}
{{- end -}}
{{- $replicas -}}
{{- end -}}

{{- define "aidash.databaseConnectionBudget" -}}
{{- $workerReplicas := include "aidash.workerMaxReplicas" . | int -}}
{{- $replicas := add .Values.server.replicas $workerReplicas -}}
{{- /* A rolling Deployment update surges one extra server and one extra worker
      Pod (maxSurge: 1 in workloads.yaml) while the old Pods still hold their
      connections. Colocated releases use Recreate and StatefulSets do not surge. */ -}}
{{- $colocated := or .Values.memoryRecovery.existingClaim .Values.capabilities.storage.existingClaim -}}
{{- if and (eq (include "aidash.workloadKind" .) "Deployment") (not $colocated) -}}
  {{- range $count := list .Values.server.replicas $workerReplicas -}}
    {{- if gt (int $count) 0 -}}{{- $replicas = add $replicas 1 -}}{{- end -}}
  {{- end -}}
{{- end -}}
{{- $gateways := 0 -}}
{{- if .Values.execution.egress.enabled -}}
  {{- $groups := merge (dict "shared" dict) .Values.execution.egress.ipGroups -}}
  {{- $gateways = mul (len $groups) (include "aidash.egressMaxReplicasPerGroup" . | int) -}}
{{- end -}}
{{- $previews := 0 -}}
{{- if and .Values.preview.enabled (not .Values.preview.inProcess) -}}
  {{- $previews = include "aidash.previewReplicas" . | int -}}
{{- end -}}
{{- /* Reserve three PostgreSQL superuser slots, twenty for jobs/commands,
      and eight connections per standalone Egress or Preview replica. */ -}}
{{- $maxConnections := include "aidash.databaseMaxConnections" . | int -}}
{{- $available := sub $maxConnections (add 3 20 (mul (add $gateways $previews) 8)) -}}
{{- /* A managed release may temporarily suspend both workloads during migration. */ -}}
{{- $budget := div $available (max 1 $replicas) -}}
{{- if lt $budget 12 -}}
  {{- fail (printf "database connection budget is %d per server/worker process (minimum 12): max_connections=%d, server+worker replicas (with rollout surge)=%d, maximum Egress replicas=%d, maximum Preview replicas=%d" $budget $maxConnections $replicas $gateways $previews) -}}
{{- end -}}
{{- $budget -}}
{{- end -}}

{{- define "aidash.enrolmentVolume" -}}
name: workload-enrolment
projected:
  sources:
    - serviceAccountToken:
        path: token
        audience: {{ printf "aidash-workload-issuer:%s:%s" .Release.Namespace .Release.Name | quote }}
        expirationSeconds: 600
{{- end -}}
{{- define "aidash.enrolmentMount" -}}
name: workload-enrolment
mountPath: /run/aidash/enrolment
readOnly: true
{{- end -}}

{{- define "aidash.enrolCommand" -}}
{{- list "python3" "-I" "/opt/aidash/workload_enrol.py" "--workload" .role "--cell" .root.Values.workloadCertificates.cell "--issuer" (printf "%s-workload-issuer" .root.Release.Name) "--" | toJson -}}
{{- end -}}
{{- define "aidash.materialMounts" -}}
- { name: workload, mountPath: /run/aidash/workload }
- { name: workload-trust, mountPath: /run/aidash/trust, readOnly: true }
{{- end -}}
{{- define "aidash.materialVolumes" -}}
- { name: workload, emptyDir: { medium: Memory, sizeLimit: 1Mi } }
- { name: workload-trust, configMap: { name: {{ .Release.Name }}-workload-trust } }
{{- end -}}
{{- define "aidash.workloadDatabaseURL" -}}
{{- $config := .root.Values.workloadCertificates -}}
{{- $prefix := ternary (printf "%s-environment" $config.environmentRelease) .root.Release.Name (ne $config.environmentRelease "") -}}
{{- $service := default (printf "%s-postgres.%s.svc" $prefix .root.Release.Namespace) $config.postgresService -}}
{{- printf "postgres://%s@%s:5432/%s?sslmode=verify-full&sslrootcert=/run/aidash/workload/ca.pem&sslcert=/run/aidash/workload/tls.crt&sslkey=/run/aidash/workload/tls.key" .role $service $config.databaseName -}}
{{- end -}}

{{- define "aidash.workloadNatsURL" -}}
{{- $settings := .Values.workloadCertificates -}}
{{- $prefix := ternary (printf "%s-environment" $settings.environmentRelease) .Release.Name (ne $settings.environmentRelease "") -}}
{{- printf "tls://%s:4222" (default (printf "%s-nats.%s.svc" $prefix .Release.Namespace) $settings.natsService) -}}
{{- end -}}

{{- define "aidash.workloadReady" -}}
exec: { command: [python3, -I, /opt/aidash/workload_enrol.py, --ready, {{ . | toString | quote }}] }
{{- end -}}

{{- define "aidash.runnerCallers" -}}
{{- $callers := list "server" "worker" "migration" -}}
{{- if and .Values.preview.enabled (not .Values.preview.inProcess) .Values.execution.runner.appPods.image -}}
{{- $callers = append $callers "preview" -}}
{{- end -}}
{{- toJson $callers -}}
{{- end -}}

{{- /* App API tokens are signed with a key derived from the Deployment's framework
key. A gateway that signs or checks them has to derive the same one as the server. */ -}}
{{- define "aidash.frameworkKeyEnv" -}}
{{- with .Values.server.existingSecret | default .Values.existingSecret -}}
- { name: REINHARDT_SECRET_KEY, valueFrom: { secretKeyRef: { name: {{ . | quote }}, key: REINHARDT_SECRET_KEY, optional: true } } }
{{- end -}}
{{- end -}}
