# Open questions

Still unsettled. Each is a fact to establish by a test, not a design dependency; the answer goes
into [design.md](design.md).

1. **The `/metrics` exporter's names.** opentelemetry-prometheus keeps one instrumentation API
   for `/metrics` and OTLP, but its documentation does not say whether it adds unit suffixes. A
   test must show `http_server_request_duration_seconds`; if it does not, `/metrics` uses
   prometheus-client fed from the same instruments.
2. **tracing-loki under failure.** Its documentation does not say how it batches or what happens
   when Loki is down. A test must show it never blocks and drops with a bounded queue; if not,
   cachedaddy wraps it or pushes to Loki itself.
3. **Hashing on the request path.** Envoy's header hash policy and Envoy Gateway's header-based
   consistent hash are not documented to accept `:path`. To check on a test VM. Affinity is an
   optimisation only, so the answer changes the example deployment, not the design.
