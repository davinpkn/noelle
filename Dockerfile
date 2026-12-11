# syntax=docker/dockerfile:1

FROM rust:1-slim-bookworm AS builder

WORKDIR /src

# Copy manifests first to cache dependency compilation when only source changes.
COPY Cargo.toml Cargo.lock ./
COPY crates/noelle/Cargo.toml crates/noelle/Cargo.toml
COPY crates/noelle-engine/Cargo.toml crates/noelle-engine/Cargo.toml
COPY crates/noelle-tds/Cargo.toml crates/noelle-tds/Cargo.toml
COPY crates/noelle-types/Cargo.toml crates/noelle-types/Cargo.toml

COPY crates ./crates

RUN cargo build --release --locked -p noelle --bin noelle \
    && strip target/release/noelle

FROM gcr.io/distroless/cc-debian12:nonroot

LABEL org.opencontainers.image.title="noelle" \
      org.opencontainers.image.description="A fast, ARM-ready, in-memory SQL Server-compatible database for tests" \
      org.opencontainers.image.source="https://github.com/davinpkn/noelle" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"

COPY --from=builder /src/target/release/noelle /usr/local/bin/noelle

EXPOSE 1433

ENTRYPOINT ["/usr/local/bin/noelle"]
CMD ["serve", "--host", "0.0.0.0", "--port", "1433", "--database", "demo"]
