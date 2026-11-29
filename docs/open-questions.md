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
5. **Eviction across replicas.** Within one process, pins keep the orphan sweep from deleting a
   blob that a commit is about to refer to again or a client is reading (design.md, *Eviction*).
   Replicas sharing an S3 bucket and PostgreSQL do not see each other's pins: replica B's `put`
   can find an object already there (a no-op) just before replica A's sweep forgets and deletes
   it, and B's `put_entry` then refers to bytes that are gone; and a read on B outlasting the
   grace can fail mid-stream. Options to weigh when replicas are built: one sweeper (a lease),
   a `put` that always rewrites, or a per-blob "committing" mark in PostgreSQL that
   `forget_orphan` honours; and a grace longer than the longest read. A lost object is
   repaired by the next request for it (the blob store answers not found, so it is fetched
   again) and by startup reconciliation, so this costs refetches, never wrong bytes; still to
   settle before replicas ship. What the S3 store adds to the list is in design.md (*Blob
   store*, *S3*: replicas will need more).

## Settled

1. **The `/metrics` exporter's names** (settled 2026-11-29). opentelemetry-prometheus 0.33.1
   does add unit suffixes: a histogram `http.server.request.duration` with unit `s` comes out as
   `http_server_request_duration_seconds` (`_bucket`, `_sum`, `_count`), a counter in `By` as
   `…_bytes_total`. So `/metrics` uses it, fed by the same OpenTelemetry instruments OTLP will
   read; prometheus-client is not needed. Tested in a scratch program, and kept tested by
   `cachedaddy-core`'s `metrics_use_the_prometheus_names`. Details in design.md's
   *Observability*.
