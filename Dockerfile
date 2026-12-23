# Multi-stage build → a static musl binary on a distroless/static base
# (M7 §7.2). No shell, no libc in the final image; just the gateway.
#
#   docker build -t lumen .
#   docker run -p 8080:8080 -v ./config.toml:/config.toml -e OPENAI_API_KEY lumen

# --- build stage: static musl binary --------------------------------------
# Alpine's Rust defaults to the *-musl target, producing a fully static binary.
# build-base gives the C toolchain that libsqlite3-sys (bundled) needs.
FROM rust:1.100-alpine AS builder
RUN apk add --no-cache musl-dev build-base
WORKDIR /build
COPY . .
# The release profile already strips and LTO-thins (see Cargo.toml).
RUN cargo build --release --bin lumen \
    && cp target/release/lumen /lumen

# --- runtime stage: distroless static, non-root ---------------------------
FROM gcr.io/distroless/static-debian13:nonroot
COPY --from=builder /lumen /lumen
# OCI annotations on the pushed image: `source` is what Renovate reads from the
# latest stable tag to find this repository, so its docker-tag update PRs carry
# the release notes. Keep the other keys aligned with Cargo.toml / the repo.
LABEL org.opencontainers.image.source="https://github.com/qdequele/lumen"
LABEL org.opencontainers.image.description="LUMEN — Lightweight Unified Model ENdpoint: fast, self-hostable universal LLM gateway (chat, embeddings, rerank)"
LABEL org.opencontainers.image.licenses="Apache-2.0"
EXPOSE 8080
# Bind to all interfaces inside the container (override in config as needed).
ENV LUMEN_SERVER__HOST=0.0.0.0
ENTRYPOINT ["/lumen"]
CMD ["--config", "/config.toml"]
