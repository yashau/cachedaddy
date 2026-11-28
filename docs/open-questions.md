# Open questions

Still unsettled. Each is a fact to establish by a test, not a design dependency; the answer goes
into [design.md](design.md). Numbers stay with their question once settled.

2. **tracing-loki under failure.** Its documentation does not say how it batches or what happens
   when Loki is down. A test must show it never blocks and drops with a bounded queue; if not,
   cachedaddy wraps it or pushes to Loki itself.
3. **Hashing on the request path.** Envoy's header hash policy and Envoy Gateway's header-based
   consistent hash are not documented to accept `:path`. To check on a test VM. Affinity is an
   optimisation only, so the answer changes the example deployment, not the design.
4. **Spool throughput.** The fetcher writes and reads its spool through the blocking pool, one
   `pwrite` per upstream chunk and one `pread` of up to 64 KiB per reader step. In process, a
   256 MiB body misses and hits in a few seconds in a debug build; whether that keeps a 10 Gb/s
   link full with many readers is to measure on a test VM. If not, chunks are batched before
   writing and readers read larger steps; the design does not change.

## Settled

1. **The `/metrics` exporter's names** (settled 2026-11-29). opentelemetry-prometheus 0.33.1
   does add unit suffixes: a histogram `http.server.request.duration` with unit `s` comes out as
   `http_server_request_duration_seconds` (`_bucket`, `_sum`, `_count`), a counter in `By` as
   `…_bytes_total`. So `/metrics` uses it, fed by the same OpenTelemetry instruments OTLP will
   read; prometheus-client is not needed. Tested in a scratch program, and kept tested by
   `cachedaddy-core`'s `metrics_use_the_prometheus_names`. Details in design.md's
   *Observability*.
