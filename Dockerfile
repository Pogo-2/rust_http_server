# syntax=docker/dockerfile:1
#
# The server on its own, serving /app/static. That folder holds a placeholder
# page; sites build on this image and replace it with their own files, e.g.
#     FROM rust_http_server:latest
#     USER root
#     RUN rm -rf /app/static
#     COPY static /app/static
#     USER app
# or mount a folder over it: docker run -v ./my-site:/app/static ...

# ---- Build stage -------------------------------------------------------------
FROM rust:1-slim-trixie AS builder
WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src

# Cache mounts keep the cargo registry and build artifacts between builds,
# so rebuilds after small code changes are fast. The binary is copied out of
# the cached target directory in the same step.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked \
 && cp target/release/rust_http_server /usr/local/bin/rust_http_server

# ---- Runtime stage -----------------------------------------------------------
FROM debian:trixie-slim AS runtime

# CA certificates are needed for HTTPS log export to PostHog.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*

# Run as an unprivileged user.
RUN useradd --system --uid 10001 --no-create-home app

WORKDIR /app
COPY --from=builder /usr/local/bin/rust_http_server /usr/local/bin/rust_http_server
COPY static ./static

# Inside a container the server must listen on 0.0.0.0, not 127.0.0.1,
# or it can't be reached through the published port.
ENV HTTP_ADDR=0.0.0.0:8080 \
    STATIC_DIR=/app/static

EXPOSE 8080
USER app

CMD ["rust_http_server"]
