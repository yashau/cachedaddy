# cachedaddy Helm chart

Deploys cachedaddy, the image built by the repository's `Dockerfile`, with its configuration in a
ConfigMap and its secrets from Secrets you already have.

```sh
helm install cache deploy/helm/cachedaddy --values my-values.yaml
```

Every value is documented in [values.yaml](values.yaml) and typed in
[values.schema.json](values.schema.json), which also refuses unknown top-level keys.

**The image tag is yours to set.** The chart is installed from a checkout, whose `appVersion` is
`0.0.0`: no release, and no image published under that tag. So the chart refuses to render
unless `image.tag` names a published tag (a release's version such as `2026.12.0`, `2026.12` to
follow a month's releases, or `sha-<full commit>` for a development build) or `image.digest`
pins one.

## Two shapes

**One pod on a volume** (the default): filesystem blobs and redb metadata on a
PersistentVolumeClaim at `/var/lib/cachedaddy`, one replica, replaced with the `Recreate`
strategy (two pods must never open the same redb file, and a `ReadWriteOnce` volume attaches to
one node). It is a Deployment rather than a StatefulSet: there is one pod and one claim, so a
StatefulSet's per-pod identity and claim templates add nothing, and the same workload serves the
replicated shape below unchanged.

**Replicas on shared storage**: `replicaCount` above 1 needs `config.blob.type: s3`,
`config.metadata.type: postgres`, `config.coordination.type: postgres` (the leases that make N
concurrent misses one upstream fetch) and `persistence.enabled: false` (each pod spools on an
emptyDir). The chart refuses to render any other combination with more than one replica. Pods are
replaced by a rolling update gated by `/readyz`.

**Streaming between replicas** (`internal.enabled`, with replicas): each pod also runs
cachedaddy's internal listener on `internal.port` (never on the client Service), and a pod whose
fetch finds another pod fetching the same object streams it from that pod as it arrives, instead
of waiting for the whole fetch and its upload. Pods sign their requests with a shared secret from
an existing Secret (`internal.secret.name`; at least 32 bytes, `openssl rand -hex 32`) and name
their own address in the leases they hold: the pod IP by default (IPv4 or IPv6; an IPv6 one is
bracketed in the internal URL), or with `internal.advertise: dns` the pod's name under the
headless Service `<release>-internal` (for certificates issued for names). `internal.tls.secretName` adds TLS between pods
(a Secret with `tls.crt`, `tls.key` and `ca.crt`, as cert-manager writes; `serverName` when the
certificate does not name pod IPs), and `internal.networkPolicy.enabled` lets only the release's
pods reach the internal port. To rotate the secret: put the new one under
`internal.secret.rotatingKey` and roll, swap the two keys and roll, then empty `rotatingKey`.

```sh
kubectl create secret generic cachedaddy-internal --from-literal=secret="$(openssl rand -hex 32)"
```

## IPv6

The chart's listeners are on `[::]`, which takes IPv6 and IPv4 alike, so the same values serve
an IPv4, a dual-stack and an IPv6-only cluster: the probes, the ServiceMonitor's scrapes and the
pods' streams to each other reach the pod's address of whichever family it has. The Services
take the cluster's default family unless `service.ipFamilyPolicy` and `service.ipFamilies` say
otherwise (applied to the client, admin and internal Services alike). On an IPv6-only cluster:

```yaml
service:
  ipFamilyPolicy: SingleStack
  ipFamilies: [IPv6]
config:
  listener:
    - address: "[::]:8080"
      # An ingress controller's pod network, to trust its forwarded headers:
      trusted_proxies: ["fd00:10:42::/56"]
  cache:
    - name: pypi
      type: pypi
      hosts: ["pypi.cache.example.org"]
      upstream: "https://pypi.org/simple/"
      # Upstreams with only IPv4 addresses are reached through the cluster's NAT64 and DNS64.
      # The well-known 64:ff9b::/96 needs nothing; a network-specific prefix is listed, so a
      # redirect to a private IPv4 address behind it is still refused:
      fetch:
        nat64_prefixes: ["2001:db8:64::/96"]
```

Upstream requests go straight to the upstream: the cache does not use an HTTP proxy
(`HTTPS_PROXY` is not read for upstream fetches), so an IPv6-only cluster needs NAT64 and DNS64,
or upstreams that have IPv6 addresses, rather than an egress proxy. See the docs, "IPv6".

## What the chart checks

Rendering fails, with the reason, when:

- `replicaCount` is above 1 without S3, PostgreSQL metadata and PostgreSQL leases, or with
  persistence on;
- `config.admin.address` is not on `ports.admin` or is a loopback address (the probes and
  `/metrics` reach it on the pod's address);
- no `config.listener` address uses `ports.http` (the Service's target);
- `internal.enabled` without PostgreSQL leases, without `internal.secret.name`, or with
  `config.internal` set by hand (the chart writes it);
- `terminationGracePeriodSeconds` is not longer than `config.shutdown.grace` plus
  `preStopSleepSeconds`, so Kubernetes would kill the pod before its drain ends (left empty, it
  is derived: grace + sleep + 15 s);
- a value fails the schema.

`NOTES.txt` warns when there are no caches, when a single-node store runs without persistence
(the cache dies with the pod) and when a store's path is outside `/var/lib/cachedaddy` (the root
filesystem is read-only).

## Configuration

`config` is cachedaddy's configuration file written as YAML: each map becomes a TOML table, each
list of maps an array of tables (`listener`, `cache`, `exporter`), and whole numbers stay
integers. The keys are cachedaddy's own (the docs, "Configuration"). Validate the result
with the image itself:

```sh
helm template cache deploy/helm/cachedaddy --values my-values.yaml \
  --show-only templates/configmap.yaml   # then `cachedaddy check-config` on config.toml
```

The pod restarts when the rendered configuration changes (`rollOnConfigChange`).

`mallocArenaMax` (default `2`) sets `MALLOC_ARENA_MAX`, which bounds the memory glibc's malloc
keeps after short-lived threads free it (the docs, "Memory cap"); `null` leaves glibc's
default.

## Secrets

Never in `config`: it is a ConfigMap. Two routes, both from existing Secrets
(the docs, "Secrets managers"):

- `secretEnv`: an environment variable from a Secret key: a `CACHEDADDY_*` override of a secret
  setting, or `PGPASSWORD`, `AWS_*` and the like.
- `secretFiles`: a Secret mounted as files, named in the configuration by `<key>_file`
  (`password_file`, `secret_access_key_file`, `authorization_file` in `fetch.headers`). The mode
  defaults to `0440`, owned by the pod's `fsGroup`: cachedaddy refuses a secret file other users
  may read, so Kubernetes' default `0644` would not start. Files are re-read on SIGHUP.

## Probes and shutdown

Probes use the admin listener: `startupProbe` on `/startupz`, `livenessProbe` on `/livez`,
`readinessProbe` on `/readyz` (which also asks the blob store, with a 2 s limit). On termination
the pod first sleeps `preStopSleepSeconds` (endpoints drop it meanwhile), then cachedaddy gets
SIGTERM, stops accepting, answers `/readyz` 503 and drains for up to `config.shutdown.grace`.

## Security

Non-root (65532, the image's `nonroot`), read-only root filesystem, every capability dropped, no
privilege escalation, seccomp `RuntimeDefault`, no service account token. Listen on ports above
1024 and let the Service map port 80 or 443.

## Metrics

`serviceMonitor.enabled` creates a Prometheus Operator ServiceMonitor for `/metrics`, through a
separate admin Service (also available alone with `adminService.enabled`); the admin port is never
on the client Service. With `config.admin.auth` set, `/metrics` and the stats API need a credential
(the probes never do): give the ServiceMonitor a token from a Secret with
`serviceMonitor.authorization` (`{type: Bearer, credentials: {name: <secret>, key: <key>}}`), a
token of a principal of one of the schemes `admin.auth` names.
