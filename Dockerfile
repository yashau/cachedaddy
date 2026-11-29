# syntax=docker/dockerfile:1.22@sha256:4a43a54dd1fedceb30ba47e76cfcf2b47304f4161c0caeac2db1c61804ea3c91
#
# The cachedaddy container image: the binary on distroless's glibc base, non-root, no shell.
#
#   docker buildx build --platform linux/amd64,linux/arm64 -t cachedaddy .
#
# The binary is dynamically linked against glibc (it carries ring's and zstd's C code, and needs
# no other C library: no OpenSSL), so the base is distroless `cc` (glibc, libgcc, CA
# certificates, a `nonroot` user, 65532) rather than `static`; docs/design.md, "Container image",
# has why it is not a static musl build. The build stage runs on the builder's own platform and
# cross-compiles for each target, so an arm64 image needs no emulation.
#
# Every input is pinned: the Dockerfile frontend, both base images by digest, the Rust toolchain
# (the build image is the toolchain pinned in mise.toml and rust-toolchain.toml: the three move
# together), the cross C compiler from the Debian snapshot the build image was made from, and the
# crates by Cargo.lock. With SOURCE_DATE_EPOCH set (as the image workflow does) BuildKit also
# fixes the timestamps, so the same commit builds the same image.
#
# Nothing in the image writes outside /var/lib/cachedaddy (the spool, and the default place for
# fs blobs and the redb file), so it runs with a read-only root filesystem and a volume there.

ARG RUST_IMAGE=docker.io/library/rust:1.100.0-slim-trixie@sha256:24516ae4487ab804e3db145c93f7240e58e225587ab9b7c62ea31a218727bf67
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot@sha256:29ee70762214fe8190cea04ef1c0a84a8365879e047ce8f911ae5a5ab2355fa2

FROM --platform=$BUILDPLATFORM ${RUST_IMAGE} AS build
ARG TARGETARCH
ARG BUILDARCH
# The Debian snapshot the build image's own packages come from (its
# /etc/apt/sources.list.d/debian.sources names it), so the cross compiler is the one that was
# current then, not whatever the mirror has today. Move it with RUST_IMAGE.
ARG DEBIAN_SNAPSHOT=20261123T000000Z
# The toolchain is the image's; this overrides rust-toolchain.toml, which would otherwise make
# rustup fetch clippy and rustfmt, which a build does not need.
ENV RUSTUP_TOOLCHAIN=1.100.0 \
    CARGO_INCREMENTAL=0 \
    CARGO_TERM_COLOR=never
# A C cross compiler and the Rust target, only when the target is not the builder's own
# architecture (ring and zstd-sys compile C).
# The packages' versions are pinned by the snapshot, not by name (DL3008).
# hadolint ignore=DL3008
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) triple=x86_64-unknown-linux-gnu; var=X86_64_UNKNOWN_LINUX_GNU; gnu=x86-64; deb=amd64; cc=x86_64-linux-gnu-gcc ;; \
      arm64) triple=aarch64-unknown-linux-gnu; var=AARCH64_UNKNOWN_LINUX_GNU; gnu=aarch64; deb=arm64; cc=aarch64-linux-gnu-gcc ;; \
      *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    echo "$triple" > /triple; \
    if [ "$TARGETARCH" != "$BUILDARCH" ]; then \
      apt-get update -q --snapshot "$DEBIAN_SNAPSHOT"; \
      apt-get install -y -q --no-install-recommends --snapshot "$DEBIAN_SNAPSHOT" \
        "gcc-$gnu-linux-gnu" "libc6-dev-$deb-cross"; \
      rm -r /var/lib/apt/lists; \
      rustup target add "$triple"; \
      printf 'export TARGET_CC=%s\nexport CARGO_TARGET_%s_LINKER=%s\n' "$cc" "$var" "$cc" > /cross.env; \
    else \
      : > /cross.env; \
    fi
WORKDIR /src
COPY . .
# Cached registry and target directory: they speed up a rebuild and never reach the image.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked,id=cachedaddy-target-$TARGETARCH \
    set -eu; \
    . /cross.env; \
    triple="$(cat /triple)"; \
    cargo build --release --locked --target "$triple" -p cachedaddy; \
    mkdir -p /out/var/lib/cachedaddy; \
    cp "target/$triple/release/cachedaddy" /out/cachedaddy

FROM ${RUNTIME_IMAGE}
COPY --from=build /out/cachedaddy /usr/local/bin/cachedaddy
# The data directory, owned by the runtime user, so a fresh Docker volume mounted here (which
# takes the image directory's owner) is writable without a chown.
COPY --from=build --chown=65532:65532 /out/var/lib/cachedaddy /var/lib/cachedaddy
USER 65532:65532
# The client listener and the admin listener (/livez, /readyz, /startupz, /metrics) that the
# configuration is expected to name; the defaults bind the admin listener to loopback only.
EXPOSE 8080 9464
# No HEALTHCHECK: the binary has no check command and the image has no shell or HTTP client.
# Orchestrators probe the admin listener's /livez, /readyz and /startupz instead.
ENTRYPOINT ["/usr/local/bin/cachedaddy"]
CMD ["serve", "--config", "/etc/cachedaddy/config.toml"]
LABEL org.opencontainers.image.title="cachedaddy" \
      org.opencontainers.image.description="An all-in-one, modular download cache in one binary" \
      org.opencontainers.image.source="https://github.com/yashau/cachedaddy" \
      org.opencontainers.image.licenses="MIT"
