{{- define "ignis.fullname" -}}
{{- if contains "ignis" .Release.Name -}}{{ .Release.Name | trunc 63 | trimSuffix "-" }}{{- else -}}{{ printf "%s-ignis" .Release.Name | trunc 63 | trimSuffix "-" }}{{- end -}}
{{- end -}}

{{- define "ignis.labels" -}}
app.kubernetes.io/name: ignis
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version }}
{{- end -}}

{{- define "ignis.selector" -}}
app.kubernetes.io/name: ignis
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "ignis.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}{{ default (include "ignis.fullname" .) .Values.serviceAccount.name }}{{- else -}}{{ default "default" .Values.serviceAccount.name }}{{- end -}}
{{- end -}}

{{- define "ignis.secretName" -}}
{{- default (include "ignis.fullname" .) .Values.existingSecret -}}
{{- end -}}
