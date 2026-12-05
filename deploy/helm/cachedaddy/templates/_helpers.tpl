{{/* The chart's name, and the release's full name (63 characters at most, a DNS label). */}}
{{- define "cachedaddy.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "cachedaddy.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "cachedaddy.selectorLabels" -}}
app.kubernetes.io/name: {{ include "cachedaddy.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "cachedaddy.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "cachedaddy.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "cachedaddy.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "cachedaddy.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{- define "cachedaddy.image" -}}
{{- if .Values.image.digest -}}
{{- printf "%s@%s" .Values.image.repository .Values.image.digest -}}
{{- else -}}
{{- printf "%s:%s" .Values.image.repository (default .Chart.AppVersion .Values.image.tag) -}}
{{- end -}}
{{- end -}}

{{- define "cachedaddy.claimName" -}}
{{- default (printf "%s-data" (include "cachedaddy.fullname" .)) .Values.persistence.existingClaim -}}
{{- end -}}

{{/*
Whole numbers in a map, recursively, as integers. Helm reads every number in a values file as a
float, which toToml writes as 1024.0 (or 1.0e+10), and cachedaddy's integer settings refuse a
float. Mutates the map it is given: call it on a deep copy.
*/}}
{{- define "cachedaddy.integers" -}}
{{- $map := . -}}
{{- range $key, $value := $map -}}
{{- if and (kindIs "float64" $value) (eq $value (floor $value)) -}}
{{- $_ := set $map $key (int64 $value) -}}
{{- else if kindIs "map" $value -}}
{{- include "cachedaddy.integers" $value -}}
{{- else if kindIs "slice" $value -}}
{{- $items := list -}}
{{- range $item := $value -}}
{{- if kindIs "map" $item -}}
{{- include "cachedaddy.integers" $item -}}
{{- $items = append $items $item -}}
{{- else if and (kindIs "float64" $item) (eq $item (floor $item)) -}}
{{- $items = append $items (int64 $item) -}}
{{- else -}}
{{- $items = append $items $item -}}
{{- end -}}
{{- end -}}
{{- $_ := set $map $key $items -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
The configuration as the pod gets it, as JSON (read it back with fromJson): the config value with
the single-node stores filled in where `blob` or `metadata` is left out. They are filled in here
rather than set in values.yaml because Helm merges maps: a `blob` given for S3 would otherwise
keep the default's `path` and be refused.
*/}}
{{- define "cachedaddy.config" -}}
{{- $config := deepCopy (.Values.config | default dict) -}}
{{- if not $config.blob -}}
{{- $_ := set $config "blob" (dict "type" "fs" "path" "/var/lib/cachedaddy/blobs") -}}
{{- end -}}
{{- if not $config.metadata -}}
{{- $_ := set $config "metadata" (dict "type" "redb" "path" "/var/lib/cachedaddy/metadata.redb") -}}
{{- end -}}
{{- with .Values.internal -}}
{{- if .enabled -}}
{{- $internal := dict "address" (printf "[::]:%v" .port) "secret_file" "/run/secrets/cachedaddy/internal/secret" -}}
{{- if .secret.rotatingKey -}}
{{- $_ := set $internal "rotating_secret_file" "/run/secrets/cachedaddy/internal/rotating-secret" -}}
{{- end -}}
{{- if .tls.secretName -}}
{{- $tls := dict "cert" "/run/secrets/cachedaddy/internal-tls/tls.crt" "key" "/run/secrets/cachedaddy/internal-tls/tls.key" "ca_file" "/run/secrets/cachedaddy/internal-tls/ca.crt" -}}
{{- if .tls.serverName -}}
{{- $_ := set $tls "server_name" .tls.serverName -}}
{{- end -}}
{{- $_ := set $internal "tls" $tls -}}
{{- end -}}
{{- $_ := set $config "internal" $internal -}}
{{- end -}}
{{- end -}}
{{- toJson $config -}}
{{- end -}}

{{/*
The address a pod names in the leases it holds, from its environment (POD_IP, POD_NAME,
POD_NAMESPACE): its IP, bare (cachedaddy adds the internal port, and brackets an IPv6 address),
or its name under the headless internal Service.
*/}}
{{- define "cachedaddy.advertise" -}}
{{- if eq .Values.internal.advertise "dns" -}}
{{- printf "$(POD_NAME).%s-internal.$(POD_NAMESPACE).svc:%v" (include "cachedaddy.fullname" .) .Values.internal.port -}}
{{- else -}}
$(POD_IP)
{{- end -}}
{{- end -}}

{{/* A Service's IP families (service.ipFamilyPolicy, service.ipFamilies), when set. */}}
{{- define "cachedaddy.ipFamilies" -}}
{{- with .Values.service.ipFamilyPolicy }}
ipFamilyPolicy: {{ . }}
{{- end }}
{{- with .Values.service.ipFamilies }}
ipFamilies:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- end -}}

{{/* The configuration file, as TOML. */}}
{{- define "cachedaddy.configToml" -}}
{{- $config := include "cachedaddy.config" . | fromJson -}}
{{- include "cachedaddy.integers" $config -}}
{{- toToml $config -}}
{{- end -}}

{{/* Whether a store lives on the pod's volume rather than a shared service. */}}
{{- define "cachedaddy.localStorage" -}}
{{- $config := include "cachedaddy.config" . | fromJson -}}
{{- if or (eq $config.blob.type "fs") (eq $config.metadata.type "redb") -}}true{{- end -}}
{{- end -}}

{{/*
A cachedaddy duration ("30s", "2m", "500ms") in whole seconds, rounded up. Fails on anything
else, naming the key.
*/}}
{{- define "cachedaddy.seconds" -}}
{{- $value := toString .value -}}
{{- if not (regexMatch "^[0-9]+(ms|s|m|h|d)$" $value) -}}
{{- fail (printf "%s: %q is not a duration this chart can read (a whole number with ms, s, m, h or d)" .key $value) -}}
{{- end -}}
{{- $number := regexFind "^[0-9]+" $value | int64 -}}
{{- $unit := regexFind "[a-z]+$" $value -}}
{{- if eq $unit "ms" -}}{{ div (add $number 999) 1000 }}
{{- else if eq $unit "s" -}}{{ $number }}
{{- else if eq $unit "m" -}}{{ mul $number 60 }}
{{- else if eq $unit "h" -}}{{ mul $number 3600 }}
{{- else -}}{{ mul $number 86400 }}
{{- end -}}
{{- end -}}

{{/* shutdown.grace in seconds (cachedaddy's default is 30s). */}}
{{- define "cachedaddy.graceSeconds" -}}
{{- $grace := (.Values.config.shutdown | default dict).grace | default "30s" -}}
{{- include "cachedaddy.seconds" (dict "key" "config.shutdown.grace" "value" $grace) -}}
{{- end -}}

{{/* The pod's termination grace period: set, or derived from shutdown.grace. */}}
{{- define "cachedaddy.terminationGracePeriodSeconds" -}}
{{- $floor := add (include "cachedaddy.graceSeconds" . | int64) (.Values.preStopSleepSeconds | int64) -}}
{{- if kindIs "invalid" .Values.terminationGracePeriodSeconds -}}
{{- add $floor 15 -}}
{{- else -}}
{{- $set := .Values.terminationGracePeriodSeconds | int64 -}}
{{- if le $set $floor -}}
{{- fail (printf "terminationGracePeriodSeconds (%d) must be longer than config.shutdown.grace plus preStopSleepSeconds (%d), or Kubernetes kills cachedaddy before its drain ends" $set $floor) -}}
{{- end -}}
{{- $set -}}
{{- end -}}
{{- end -}}

{{/* The port of a "host:port" or "[v6]:port" address, or "" when there is none. */}}
{{- define "cachedaddy.port" -}}
{{- regexFind "[0-9]+$" (toString .) -}}
{{- end -}}

{{/*
The checks no schema can make: storage that is safe for the replica count, and listeners on the
container's ports. Renders nothing; fails the install with the reason.
*/}}
{{- define "cachedaddy.validate" -}}
{{- $config := include "cachedaddy.config" . | fromJson -}}
{{- $replicas := .Values.replicaCount | int -}}
{{- if gt $replicas 1 -}}
{{- $blob := ($config.blob | default dict).type | default "" -}}
{{- $metadata := ($config.metadata | default dict).type | default "" -}}
{{- $coordination := ($config.coordination | default dict).type | default "in-process" -}}
{{- if or (ne $blob "s3") (ne $metadata "postgres") (ne $coordination "postgres") -}}
{{- fail (printf "replicaCount %d needs shared storage: config.blob.type \"s3\", config.metadata.type \"postgres\" and config.coordination.type \"postgres\" (have %q, %q, %q). The filesystem store and redb are single-node, and without PostgreSQL leases replicas fetch the same miss each" $replicas $blob $metadata $coordination) -}}
{{- end -}}
{{- if .Values.persistence.enabled -}}
{{- fail (printf "replicaCount %d with persistence.enabled: one ReadWriteOnce claim cannot serve every pod, and replicas keep nothing on a volume (each spools on an emptyDir). Set persistence.enabled to false" $replicas) -}}
{{- end -}}
{{- end -}}
{{- $admin := ($config.admin | default dict).address | default "" -}}
{{- if or (ne (include "cachedaddy.port" $admin) (toString .Values.ports.admin)) (regexMatch "^(127\\.|\\[::1\\]|localhost)" $admin) -}}
{{- fail (printf "config.admin.address (%q) must listen on ports.admin (%v), on an address the kubelet can reach (e.g. \"[::]:%v\"): the probes and /metrics use it" $admin .Values.ports.admin .Values.ports.admin) -}}
{{- end -}}
{{- $http := false -}}
{{- range $listener := $config.listener | default list -}}
{{- if eq (include "cachedaddy.port" $listener.address) (toString $.Values.ports.http) -}}
{{- $http = true -}}
{{- end -}}
{{- end -}}
{{- if not $http -}}
{{- fail (printf "no config.listener address uses ports.http (%v): the Service sends clients there" .Values.ports.http) -}}
{{- end -}}
{{- if .Values.internal.enabled -}}
{{- $coordination := ($config.coordination | default dict).type | default "in-process" -}}
{{- if ne $coordination "postgres" -}}
{{- fail (printf "internal.enabled streams between replicas, which needs config.coordination.type \"postgres\" (have %q)" $coordination) -}}
{{- end -}}
{{- if not .Values.internal.secret.name -}}
{{- fail "internal.enabled needs internal.secret.name: an existing Secret with the shared secret the pods sign their requests with" -}}
{{- end -}}
{{- if has (toString .Values.internal.port) (list (toString .Values.ports.http) (toString .Values.ports.admin)) -}}
{{- fail (printf "internal.port (%v) must differ from ports.http and ports.admin" .Values.internal.port) -}}
{{- end -}}
{{- end -}}
{{- if (.Values.config | default dict).internal -}}
{{- fail "config.internal is written by the chart from the internal value; leave it out of config" -}}
{{- end -}}
{{- $_ := include "cachedaddy.terminationGracePeriodSeconds" . -}}
{{- if and (not .Values.image.digest) (not .Values.image.tag) (eq .Chart.AppVersion "0.0.0") -}}
{{- fail "image.tag or image.digest is needed: this chart is a checkout's, which names no release (appVersion 0.0.0), and no image is published under that tag. Set image.tag to a published tag (a release's version, such as 2026.12.0, or sha-<full commit> for a development build) or image.digest" -}}
{{- end -}}
{{- end -}}
