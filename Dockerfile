# Container image for dataforseo-proxy (plan §13.1).
#
# Multi-stage: dependencies compile in a cached layer, the service binary is
# built with `--locked`, and the runtime stage holds only the binary. Base
# tags are pinned (never :latest); the builder's toolchain tag matches
# rust-toolchain.toml so the same compiler builds locally and in the image.
#
# Run-time contract: non-root (uid 1000), read-only root filesystem, every
# write goes to the /data volume (database, WAL, lock file, pre-migration
# copies). Credential files arrive named by DFS_LOGIN_FILE and
# DFS_PASSWORD_FILE; the service starts and serves stored answers without
# them (plan §8.1 EC-09). `/v1/status` reports the version from the same
# VERSION file the image tag carries, checked below at build time.
#
# Build (from the repository root):
#   docker build --build-arg VERSION="$(cat VERSION)" \
#     -t ronaldraygun/dataforseo-proxy:"$(cat VERSION)" .

FROM rust:1.97.1-alpine3.21 AS build
# The alpine builder targets x86_64-unknown-linux-musl (dynamically linked
# against musl); the runtime stage below is the matching alpine release, so
# no libc has to be carried. Global +crt-static is not used: it also reaches
# the host-side proc-macro compilations, which cannot build that way.
WORKDIR /build

# Dependency layer: stub sources compile first and stay cached until
# Cargo.toml or Cargo.lock changes. Every target the manifest declares
# (lib, bin, bench) gets a stub so cargo can resolve the workspace.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
RUN mkdir src benches \
    && echo "pub fn placeholder() {}" > src/lib.rs \
    && echo "fn main() {}" > src/main.rs \
    && echo "fn main() {}" > benches/hit.rs \
    && cargo build --release --locked \
    && rm src/lib.rs src/main.rs benches/hit.rs

COPY src/ src/
COPY migrations/ migrations/
COPY benches/ benches/
COPY VERSION .
# Rebuild only the crate itself; the dependency artifacts above are reused.
RUN touch src/lib.rs src/main.rs \
    && cargo build --release --locked \
    && ./target/release/dataforseo-proxy --version \
    && v="$(cat VERSION)" \
    && got="$(./target/release/dataforseo-proxy --version | sed 's/^dataforseo-proxy //')" \
    && if [ "$v" != "$got" ]; then \
         echo "VERSION ($v) does not match the built binary ($got)"; exit 1; \
       fi \
    && cp target/release/dataforseo-proxy /usr/local/bin/dataforseo-proxy

FROM alpine:3.21
ARG VERSION
LABEL org.opencontainers.image.title="dataforseo-proxy" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.description="Self-hosted DataForSEO gateway: reuse answers, hold budgets, hold the one credential" \
      org.opencontainers.image.licenses="MIT"
# Non-root uid 1000 (plan §13.1). /data exists in the image so its
# ownership survives; at run time it is a mounted volume (writable) while
# the rest of the filesystem is read-only.
RUN mkdir -p /data \
    && chown 1000:1000 /data \
    && chmod 0750 /data \
    && echo "dataforseo-proxy:x:1000:1000:dataforseo-proxy daemon:/data:/sbin/nologin" \
      >> /etc/passwd
COPY --from=build /usr/local/bin/dataforseo-proxy /dataforseo-proxy
USER 1000:1000
WORKDIR /data
# The database lives on the volume. The bind default is 0.0.0.0:8080
# (plan §13.1 private-network ingress only; publish nothing publicly).
ENV DFS_DB_FILE=/data/dataforseo-proxy.db
# DFS_LOGIN_FILE and DFS_PASSWORD_FILE are deployment configuration, not
# image defaults: they name files mounted from the secret store, and the
# service starts and serves stored answers before they exist (plan §8.1
# EC-09). No shell entrypoint: exec form only.
EXPOSE 8080
ENTRYPOINT ["/dataforseo-proxy"]
