{{/*
Expand the name of the chart.
*/}}
{{- define "rtci-turn.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
*/}}
{{- define "rtci-turn.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{/*
Chart label.
*/}}
{{- define "rtci-turn.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels.
*/}}
{{- define "rtci-turn.labels" -}}
helm.sh/chart: {{ include "rtci-turn.chart" . }}
{{ include "rtci-turn.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/*
Selector labels.
*/}}
{{- define "rtci-turn.selectorLabels" -}}
app.kubernetes.io/name: {{ include "rtci-turn.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/*
Shared container specification used by both DaemonSet and Deployment.
*/}}
{{- define "rtci-turn.podSpec" -}}
{{- with .Values.imagePullSecrets }}
imagePullSecrets:
  {{- toYaml . | nindent 2 }}
{{- end }}
hostNetwork: {{ .Values.hostNetwork }}
{{- if .Values.hostNetwork }}
dnsPolicy: {{ .Values.dnsPolicy | default "ClusterFirstWithHostNet" }}
{{- end }}
terminationGracePeriodSeconds: {{ .Values.workload.terminationGracePeriodSeconds }}
containers:
  - name: rtci-turn
    image: "{{ .Values.image.repository }}:{{ .Values.image.tag | default .Chart.AppVersion }}"
    imagePullPolicy: {{ .Values.image.pullPolicy }}
    args:
      - --config
      - /etc/rtci-turn/turnserver.conf
      - --metrics-addr
      - {{ .Values.preStopDrain.metricsAddr | quote }}
      - --drain-timeout
      - {{ .Values.turn.drainTimeout | quote }}
      - --cert-reload-interval
      - {{ .Values.turn.certReloadInterval | quote }}
      {{- if .Values.turn.alternateServer }}
      - --alternate-server
      - {{ .Values.turn.alternateServer | quote }}
      {{- end }}
      {{- if .Values.ebpf.enabled }}
      - --offload
      - {{ .Values.ebpf.mode | quote }}
      - --offload-iface
      - {{ .Values.ebpf.iface | quote }}
      {{- end }}
    ports:
      - name: turn-udp
        containerPort: {{ .Values.ports.turn }}
        protocol: UDP
      - name: turn-tcp
        containerPort: {{ .Values.ports.turn }}
        protocol: TCP
      {{- if .Values.tls.enabled }}
      - name: turns-tcp
        containerPort: {{ .Values.ports.tls }}
        protocol: TCP
      {{- end }}
      - name: {{ .Values.service.metricsPortName | default "metrics" }}
        containerPort: {{ .Values.ports.metrics }}
        protocol: TCP
    env:
      - name: RUST_LOG
        value: {{ .Values.env.RUST_LOG | default "info" | quote }}
      {{- if .Values.auth.existingSecret }}
      - name: RTCI_TURN_STATIC_AUTH_SECRET
        valueFrom:
          secretKeyRef:
            name: {{ .Values.auth.existingSecret }}
            key: {{ .Values.auth.secretKey }}
      {{- else if .Values.auth.staticAuthSecret }}
      - name: RTCI_TURN_STATIC_AUTH_SECRET
        value: {{ .Values.auth.staticAuthSecret | quote }}
      {{- end }}
    readinessProbe:
      httpGet:
        path: /admin/status
        port: {{ .Values.ports.metrics }}
        host: 127.0.0.1
      initialDelaySeconds: 2
      periodSeconds: 5
    livenessProbe:
      httpGet:
        path: /admin/status
        port: {{ .Values.ports.metrics }}
        host: 127.0.0.1
      initialDelaySeconds: 5
      periodSeconds: 15
    {{- if .Values.preStopDrain.enabled }}
    lifecycle:
      preStop:
        exec:
          command:
            - /bin/sh
            - -c
            - |
              set -eu
              ADDR="{{ .Values.preStopDrain.metricsAddr }}"
              MAX_WAIT="{{ .Values.preStopDrain.maxWaitSeconds }}"
              INTERVAL="{{ .Values.preStopDrain.pollIntervalSeconds }}"
              # Trigger graceful drain: stops accepting new Allocate requests (300 Try Alternate / 503)
              # while preserving all existing allocations and media flows.
              if command -v curl >/dev/null 2>&1; then
                curl -fsS -X POST "http://${ADDR}/admin/drain" >/dev/null || true
              elif command -v wget >/dev/null 2>&1; then
                wget -qO- --post-data="" "http://${ADDR}/admin/drain" >/dev/null || true
              else
                printf 'POST /admin/drain HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n' > /dev/tcp/127.0.0.1/{{ .Values.ports.metrics }} || true
              fi
              ELAPSED=0
              while [ "${ELAPSED}" -lt "${MAX_WAIT}" ]; do
                if command -v curl >/dev/null 2>&1; then
                  ACTIVE=$(curl -fsS "http://${ADDR}/metrics" 2>/dev/null | awk '/^rtci_turn_active_allocations /{print $2; exit}')
                elif command -v wget >/dev/null 2>&1; then
                  ACTIVE=$(wget -qO- "http://${ADDR}/metrics" 2>/dev/null | awk '/^rtci_turn_active_allocations /{print $2; exit}')
                else
                  ACTIVE=""
                fi
                if [ "${ACTIVE:-}" = "0" ]; then
                  exit 0
                fi
                sleep "${INTERVAL}"
                ELAPSED=$((ELAPSED + INTERVAL))
              done
              exit 0
    {{- end }}
    securityContext:
      {{- if .Values.ebpf.enabled }}
      runAsUser: 0
      runAsNonRoot: false
      readOnlyRootFilesystem: true
      capabilities:
        drop:
          - ALL
        add:
          - NET_BIND_SERVICE
          - BPF
          - NET_ADMIN
      {{- else }}
      {{- toYaml .Values.securityContext | nindent 6 }}
      {{- end }}
    resources:
      {{- toYaml .Values.resources | nindent 6 }}
    volumeMounts:
      - name: config
        mountPath: /etc/rtci-turn/turnserver.conf
        subPath: turnserver.conf
        readOnly: true
      {{- if .Values.tls.enabled }}
      - name: tls-certs
        mountPath: {{ .Values.tls.mountPath }}
        readOnly: true
      {{- end }}
volumes:
  - name: config
    configMap:
      name: {{ include "rtci-turn.fullname" . }}
  {{- if .Values.tls.enabled }}
  - name: tls-certs
    secret:
      secretName: {{ .Values.tls.secretName }}
      defaultMode: 0440
  {{- end }}
{{- with .Values.nodeSelector }}
nodeSelector:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- with .Values.affinity }}
affinity:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- with .Values.tolerations }}
tolerations:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- end }}
