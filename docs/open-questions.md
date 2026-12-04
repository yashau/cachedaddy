# Open questions

Still unsettled. Each is a fact to establish by a test, not a design dependency; the answer goes
into [design.md](design.md). Numbers stay with their question once settled.

3. **Hashing on the request path.** Envoy's header hash policy and Envoy Gateway's header-based
   consistent hash are not documented to accept `:path`. To check on a test VM. Affinity is an
   optimisation only, so the answer changes the example deployment, not the design.
4. **Spool throughput.** The fetcher writes and reads its spool through the blocking pool, one
   `pwrite` per upstream chunk and one `pread` of up to 64 KiB per reader step. Whether that keeps
   a 10 Gb/s link full with many readers of a fetch still arriving is to measure on a test VM,
   with the cold fills and uploads (hashing once as they stream). Hits no longer read this way
   (measured 2026-12-04): reading a blob through the blocking pool 64 KiB at a time cost a third
   of a busy server's time in hand-offs, so a hit is now read on the request's own thread with
   `RWF_NOWAIT`, or sent with `sendfile` on plain HTTP, and matches nginx per CPU-second (see
   design.md, *Serving a hit*). If the spool falls short, its readers take the same path.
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

5. **Eviction across replicas** (settled 2026-11-29). Replicas did not see each other's pins, so
   one replica's sweep could delete bytes another was committing (a put that found them stored,
   then its `put_entry`), renewing (a 304 for an entry evicted elsewhere) or reading (a long read,
   or one that started from a hot index that still held an evicted entry). Fixed with leases on the
   coordinator: a blob's lease held by commits and the sweep (so they exclude each other), read
   leases taken by reads that last half the orphan grace (which the sweep honours), a hot index
   that reads the store again after a quarter of the grace, and one sweeper at a time. A sweep
   lease alone would not have done it. Crashed replicas' multipart uploads are aborted by the S3
   store itself, hourly, under the sweep's lease, rather than left to a bucket lifecycle rule.
   Each race has a two-replica test that fails without its fix; details in design.md's
   *Eviction*, *Across replicas*, and *Blob store*, *S3*.

