# cachedaddy

An all-in-one, modular download cache: container images, apt, npm, PyPI, generic HTTP and the
GitHub Actions cache, in one Rust binary. Pluggable storage (local disk or S3 for blobs; an
embedded store or PostgreSQL for metadata) and built-in observability (Prometheus, OpenTelemetry,
Loki, Sentry). Runs on a single node first, horizontally on Kubernetes later.

Status: early development.

## License

MIT. See [LICENSE](LICENSE).
