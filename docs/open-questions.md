# Open questions

Still unsettled. Each is a fact to establish by a test, not a design dependency; the answer goes
into [design.md](design.md). Numbers stay with their question once settled.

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
   grace can fail mid-stream. A lost object is repaired by the next request for it (the blob
   store answers not found, so it is fetched again) and by startup reconciliation, so this costs
   refetches, never wrong bytes; still to settle before replicas ship. What the S3 store adds to
   the list is in design.md (*Blob store*, *S3*: replicas will need more).

   Settled by the PostgreSQL backend (2026-11-29): the metadata side of the race is safe across
   replicas. Reference counts are exact under concurrent writers on any number of replicas
   (tested with four), and `forget_orphan` deletes a record only while its count is zero, under
   the blob row's lock, so B's `put_entry` and A's `forget_orphan` cannot both win: if B's lands
   first A forgets nothing, and if A's does, B's creates the record again. What is left is only
   the bytes: B's no-op `put` before A's `DeleteObject`, and long reads. And two building blocks
   now exist: a lease table with fencing tokens judged by the database's clock (any key can be
   leased, a blob's digest too), and replicas that wait for each other's commits rather than
   fetching twice. So the options cost less than when they were listed: one sweeper is one lease
   row; a "committing" mark can be a lease on the digest that B holds from before its `put` until
   its `put_entry`, and that A's sweep must acquire before it deletes (the token fences a sweeper
   that lost it); a `put` that always rewrites costs the bytes again. A grace longer than the
   longest read is still needed for reads in any of them, unless reads are leased too. Which to
   build is the owner's to choose.

## Settled

1. **The `/metrics` exporter's names** (settled 2026-11-29). opentelemetry-prometheus 0.33.1
   does add unit suffixes: a histogram `http.server.request.duration` with unit `s` comes out as
   `http_server_request_duration_seconds` (`_bucket`, `_sum`, `_count`), a counter in `By` as
   `…_bytes_total`. So `/metrics` uses it, fed by the same OpenTelemetry instruments OTLP will
   read; prometheus-client is not needed. Tested in a scratch program, and kept tested by
   `cachedaddy-core`'s `metrics_use_the_prometheus_names`. Details in design.md's
   *Observability*.

2. **tracing-loki under failure** (settled 2026-11-29). Its source (0.2.7) shows a 512-event
   channel that drops silently when full, then an unbounded queue per level while it backs off
   from a failing Loki (up to 30 s before it drops), and no drop count. cachedaddy pushes to Loki
   itself, as JSON, on the core's bounded exporter queues, which count every drop; tested by the
   core's telemetry tests (a full queue, a refused push, an endpoint that never answers) and on
   the test VMs against Loki 3.7. Details in design.md's *Exporters*.
