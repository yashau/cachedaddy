# Open questions

Still undecided. Each has options; the owner decides, and the answer moves to
[decisions.md](decisions.md).

1. **Binary upgrades without refused connections.** A reload never restarts the process, but a
   new binary must. Options: (a) systemd socket activation, so the socket outlives the process
   and connections queue while the old one drains; (b) `SO_REUSEPORT`, the new process binds
   and becomes ready before the old one drains; (c) accept a short gap and rely on client
   retries.
2. **RFC 2136 with TSIG.** hickory-proto builds dynamic-update messages, but its documentation
   shows no TSIG signing. Options: find or write TSIG signing, or ship RFC 2136 for servers that
   authorise by address only, with Cloudflare as the only signed provider at first.
3. **The `/metrics` exporter.** opentelemetry-prometheus keeps one instrumentation API for both
   `/metrics` and OTLP, but its unit-suffix handling is not documented. If a test shows it does
   not produce `http_server_request_duration_seconds`, use prometheus-client for `/metrics` and
   bridge.
4. **The S3 client.** object_store is the default (verified: custom endpoint, ranges, multipart,
   conditional puts). OpenDAL reaches more services but its latest docs.rs build failed. Revisit
   when a non-S3 backend is wanted.
5. **Pinning RustFS in CI.** It is not in the aqua registry. Options: mise's `github:` backend on
   its versioned release zip (to be tried), or download by version and check the SHA-256 that
   GitHub records for the asset.
6. **Consistent-hash routing on the artefact path.** Envoy hashes on a header, cookie, connection
   property, query parameter or filter state; Envoy Gateway lists source IP, headers and cookie.
   Whether the request path can be the key (for example through the `:path` pseudo-header) is not
   documented in either. Until verified, the design does not rely on it.
7. **Default freshness and negative-cache times.** The defaults in design.md (10 min for most
   metadata, 2 min for apt indexes and Maven 404s, 1 min for crates' index and git refs, 30 min
   for npm packuments) are starting points to confirm against real traffic.
8. **Inter-replica streaming.** A replica waiting on another's lease streams from the owner's
   internal endpoint. Open: how that endpoint is authenticated (shared secret or mTLS) and
   whether it needs its own listener.
