# Packaging and install reference

How the Ignis connector is built, installed and what it is allowed to do in your cluster.
For the short install walkthrough see the [README](../README.md#install-as-a-raphael-connector).

## Container image

The [Dockerfile](../Dockerfile) is multi-stage: a Rust build stage, a tools stage that
downloads pinned `kubectl`, `helm` and `kustomize` and verifies each against the checksum its
upstream publishes, and a small Debian runtime stage with only `git`, `curl` and CA
certificates. It runs as the non-root user `10001` and uses `/data` for state.

Build for your own architecture:

```bash
docker build -t ignis:dev .
```

Build both release architectures (needs a buildx builder and QEMU for the foreign one):

```bash
docker run --privileged --rm tonistiigi/binfmt --install all
docker buildx create --use --name ignis-builder
docker buildx build --platform linux/amd64,linux/arm64 -t ghcr.io/awaleed-ahmed/ignis:dev .
```

Releases are published by [publish.yml](../.github/workflows/publish.yml) (see
[Publishing](#publishing)). Add `--push` to publish by hand, or `--load` with a single `--platform` to load it into the local
daemon. CI builds each architecture natively (no push) on every pull request. Tool versions
are build arguments: `--build-arg KUBECTL_VERSION=v1.36.3` and so on.

## Publishing

Pushing a final or pre-release tag like `v0.1.0` runs
[publish.yml](../.github/workflows/publish.yml) with the repository `GITHUB_TOKEN`
(`packages: write`):

1. Checks the tag matches the crate version in `controller/Cargo.toml`.
2. Builds the image natively on amd64 and arm64 and pushes one multi-arch manifest to
   `ghcr.io/awaleed-ahmed/ignis:<version>`, plus `:latest` for a final (non-pre-release) tag.
3. Lints and packages the chart with `version` and `appVersion` both set to the release
   version, so the default image tag matches, and pushes it to
   `oci://ghcr.io/awaleed-ahmed/charts/ignis`.

`contracts-v*` tags do not match the trigger. Bump `version` in `controller/Cargo.toml` before
tagging.

**Owner steps for the first release.** GHCR packages are created private. After the first
tag publishes, open the repository owner's Packages page and, for both `ignis` and
`charts/ignis`, go to Package settings, link the package to the Ignis repository if it is
not already, and change visibility to Public. Until then anonymous `docker pull` and
`helm install` fail with an authorization error. This is needed once; later versions inherit it.
Verify with a logged-out `helm show chart oci://ghcr.io/awaleed-ahmed/charts/ignis --version <x.y.z>`.

## Release binaries

Pushing a tag like `v0.1.0` runs [release-binaries.yml](../.github/workflows/release-binaries.yml).
It checks that the tag matches the crate version, builds `linux/amd64` and `linux/arm64`
natively, and attaches `ignis-<tag>-linux-<arch>.tar.gz` and a `.sha256` file to the GitHub
release. `contracts-v*` tags do not trigger it. The binaries are dynamically linked against
glibc and need `git`, `kubectl`, and (for those renderers) `helm` or `kustomize` on `PATH`.

## Why a Helm chart

The chart ([deploy/helm/ignis](../deploy/helm/ignis)) is preferred over plain manifests plus a
script because the install has three optional parts (own Secret versus chart-created Secret,
optional model settings, optional Secret rights in sandboxes) and Helm handles those with
values instead of `sed`. `helm upgrade --install` is also the upgrade and uninstall story
(`helm uninstall` removes the cluster-scoped RBAC too). The cost is needing Helm 3.

## Permissions

The connector pod runs as a dedicated ServiceAccount. It has **no cluster-admin** and no
rights on nodes, CRDs, RBAC objects, or any workload outside the sandbox flow.

The connector creates one namespace per run, named `raphael-run-<id>`, and deletes it when the
run ends. Kubernetes RBAC cannot grant rights inside a namespace that does not exist yet, so
the rules below are bound with a `ClusterRoleBinding`. **That means the namespaced rules apply
in every namespace**, including ones you did not intend, even though the connector only uses
them in `raphael-run-*`. Install it on a dedicated or non-production cluster until a
single-namespace mode exists (see "Known limits").

| Rule | Why |
| --- | --- |
| `namespaces`: create, get, list, patch, delete | Create each `raphael-run-*` sandbox, label it (pod security `restricted`, ownership, TTL), sweep leaked ones, delete it at the end. |
| `configmaps`, `services`, `serviceaccounts`, `persistentvolumeclaims`, `resourcequotas`, `limitranges`: get, list, create, patch, update | `kubectl apply` of the revision under test and of the isolation baseline (quota, limits, service account). |
| `apps` `deployments`, `statefulsets`, `daemonsets`: get, list, watch, create, patch, update | Apply the workload and watch `rollout status`. |
| `batch` `jobs`, `cronjobs`; `networking.k8s.io` `networkpolicies`, `ingresses`; `autoscaling` `horizontalpodautoscalers`; `policy` `poddisruptionbudgets`: get, list, create, patch, update | Apply those kinds when the revision contains them; network policies are also part of the isolation baseline. |
| `pods`, `pods/log`, `events`, `apps` `replicasets`: get, list, watch | **Read-only diagnosis** of the sandbox copy: failure signatures, restart reasons, logs. |
| `pods/portforward`: create | Optional HTTP health checks against a sandbox Service. |
| `secrets`: get, create, patch, update (**off by default**, `--set rbac.sandboxSecrets=true`) | Only for revisions whose manifests include Secrets. Off because, bound cluster-wide, it also allows reading Secrets everywhere. Without it, such a revision fails validation as "unavailable". |

Not granted: delete on anything but namespaces, `pods` create/exec, `nodes`, `clusterroles`,
`rolebindings`, `customresourcedefinitions`, `validatingwebhookconfigurations`, privileged
pod rights. Sandboxes are created with restricted Pod Security, a default-deny network policy
and a resource quota by the connector itself, and the revision's manifests are policy-checked
(privileged and host access are rejected) before apply. Revisions that contain RBAC objects or
CRDs fail to apply, because the connector has no rights to create them.

The pod itself runs non-root, drops all capabilities, has a read-only root filesystem and the
`RuntimeDefault` seccomp profile. The controller API binds to loopback inside the pod and has
no Service or Ingress. The connector only makes outbound calls: to Raphael, to your LLM
endpoint if configured, and to the Git hosts of the repositories it clones.

### Known limits

- Cluster-wide binding of the namespaced rules (above). Removing it needs a code change: a
  mode where all runs share one pre-created namespace with per-run resource prefixes, so the
  chart can use a namespaced `Role` instead.
- Git clones of private repositories use whatever Git credentials exist in the container.
  None are provided by the chart.

## Configuration secret

The chart creates a Secret with `RAPHAEL_CONNECTOR_DISPATCH_URL`, `RAPHAEL_CONNECTOR_TOKEN`,
`RAPHAEL_CONNECTOR_TENANT_ID` and, when set, `RAPHAEL_CONNECTOR_LLM_BASE_URL`,
`RAPHAEL_CONNECTOR_LLM_MODEL`, `RAPHAEL_CONNECTOR_LLM_API_KEY`. Values passed with `--set` are
also kept in Helm's release record, so for anything beyond a trial create the Secret yourself
and pass `--set existingSecret=<name>`:

```bash
kubectl -n ignis create secret generic ignis-config \
  --from-literal=RAPHAEL_CONNECTOR_DISPATCH_URL=https://... \
  --from-literal=RAPHAEL_CONNECTOR_TENANT_ID=... \
  --from-literal=RAPHAEL_CONNECTOR_TOKEN=...
```

## Polling cost

Raphael's core is billed per request, so the connector polls slowly and backs off when idle:

- Poll every `RAPHAEL_CONNECTOR_POLL_INTERVAL_MS` (default `10000`; chart `pollIntervalSeconds`).
- After each consecutive empty poll the delay doubles (10 s, 20 s, 40 s, 60 s, 60 s, ...) up to
  `RAPHAEL_CONNECTOR_POLL_MAX_INTERVAL_MS` (default `60000`; chart `pollMaxIntervalSeconds`).
  Each delay is shortened by a random 0-20% so connectors do not poll in lockstep, and never
  exceeds the ceiling.
- A poll that returns a job resets the delay to the base interval straight away.

Expected requests per connector over a 30-day month at the defaults:

| State | Poll calls | Heartbeat `/health` calls (60 s) | Total |
| --- | --- | --- | --- |
| Idle all month (about 54 s average delay with jitter) | about 48,000 | 43,200 | about 91,000 |
| Busy all month (a job always waiting, 10 s) | at most 259,200 | 43,200 | at most 302,400 |

The previous 1 s default was about 2.59 million poll calls a month. A real connector sits between
the two rows. To cut idle traffic further raise `pollMaxIntervalSeconds` and
`heartbeatIntervalSeconds` (for example 120 and 300); a longer ceiling delays pickup of a new job
by up to that long. Check your Vercel plan's current invocation allowance against these numbers.

## Heartbeat and contract handshake

**Heartbeat.** Every job poll (`GET /v1/tenants/{tenant}/jobs/next`) carries three request
headers: `X-Ignis-Version` (connector release), `X-Ignis-Contracts-Version` (the
`contracts-vX.Y.Z` it implements) and `X-Ignis-Last-Poll-At` (when the previous poll reached
dispatch, absent on the first). Raphael already stamps `last_used_at` on the connector row
for every authenticated poll, so the console can show "connected" today with no change. The
headers are ignored by a dispatch that does not read them. Polls happen every
`RAPHAEL_CONNECTOR_POLL_INTERVAL_MS` (default 10 s) while jobs flow and back off to
`RAPHAEL_CONNECTOR_POLL_MAX_INTERVAL_MS` (default 60 s) when idle, so the effective heartbeat
period is at most about a minute; a "connected" indicator should allow for at least two
minutes of silence. Lease renewals during long actions also authenticate and keep `last_used_at` fresh.

**Handshake.** Dispatch's unauthenticated `GET /health` reports `contracts_version`. The
connector reads it before its first poll and then every
`RAPHAEL_CONNECTOR_HEARTBEAT_INTERVAL_SECONDS` (default 60, minimum 5). The two are
compatible when the major versions match and dispatch's minor version is not newer than the
connector's (minor releases only add verbs and fields). Otherwise the connector logs
`contract version mismatch, refusing jobs` at error level and stops polling for jobs, so it
claims nothing, until a later check shows agreement. Unreachable dispatch or a missing
version leaves the state unchanged.

### Raphael-side change to store the heartbeat

Not made here. To show version and last-poll in the console:

1. In `dispatch/raphael_dispatch/app.py` `next_tenant_job` (and optionally
   `renew_tenant_job_lease`), read `X-Ignis-Version`, `X-Ignis-Contracts-Version` and
   `X-Ignis-Last-Poll-At`. Accept each only if it is at most 64 characters of
   `[0-9A-Za-z.+:-]`; ignore it otherwise.
2. In `agent/raphael_agent/identity.py`, add nullable columns to `connectors`
   (`connector_version`, `contracts_version`, `last_poll_at`; migration for the existing table
   and the Supabase schema) and a `record_connector_heartbeat(connector_id, ...)` that updates
   them in the same statement that already sets `last_used_at` in `connector_principal`.
3. Return those columns from `list_connectors` and show them on the Integrations page, with
   "Connected" when `last_used_at` is under about two minutes old.
4. Have the console show the tenant ID next to a newly created token, because the chart needs
   `raphael.tenantId`; a copy-paste `helm install` command there would shorten the install.
