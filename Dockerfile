# syntax=docker/dockerfile:1

ARG SQLCMD_VERSION=v1.11.0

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

FROM debian:bookworm-slim AS sqlcmd-fetch

ARG TARGETARCH
ARG SQLCMD_VERSION

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl bzip2 \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /opt/mssql-tools18/bin \
    && curl -fsSL "https://github.com/microsoft/go-sqlcmd/releases/download/${SQLCMD_VERSION}/sqlcmd-linux-${TARGETARCH}.tar.bz2" \
       | tar -xjf - -C /opt/mssql-tools18/bin sqlcmd \
    && chmod 0755 /opt/mssql-tools18/bin/sqlcmd

# Variant with shell utilities and Microsoft's open-source go-sqlcmd CLI
# (supports both linux/amd64 and linux/arm64) for harnesses that run
# `docker exec ... /opt/mssql-tools18/bin/sqlcmd` or `mkdir`/`cp`.
FROM debian:bookworm-slim AS tools

LABEL org.opencontainers.image.title="noelle (tools)" \
      org.opencontainers.image.description="A fast, ARM-ready, in-memory SQL Server-compatible database for tests, with sqlcmd CLI tools" \
      org.opencontainers.image.source="https://github.com/davinpkn/noelle" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /opt/mssql-tools/bin /opt/mssql-tools18/bin /var/opt/mssql/data /var/opt/mssql/backup

COPY --from=builder /src/target/release/noelle /usr/local/bin/noelle
COPY --from=sqlcmd-fetch /opt/mssql-tools18/bin/sqlcmd /opt/mssql-tools18/bin/sqlcmd

RUN ln -s /opt/mssql-tools18/bin/sqlcmd /opt/mssql-tools/bin/sqlcmd \
    && ln -s /opt/mssql-tools18/bin/sqlcmd /usr/local/bin/sqlcmd

ENV PATH="/opt/mssql-tools18/bin:${PATH}"

EXPOSE 1433

ENTRYPOINT ["/usr/local/bin/noelle"]
CMD ["serve", "--host", "0.0.0.0", "--port", "1433", "--database", "demo"]

# Default minimal distroless image.
FROM gcr.io/distroless/cc-debian12:nonroot AS minimal

LABEL org.opencontainers.image.title="noelle" \
      org.opencontainers.image.description="A fast, ARM-ready, in-memory SQL Server-compatible database for tests" \
      org.opencontainers.image.source="https://github.com/davinpkn/noelle" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"

COPY --from=builder /src/target/release/noelle /usr/local/bin/noelle

EXPOSE 1433

ENTRYPOINT ["/usr/local/bin/noelle"]
CMD ["serve", "--host", "0.0.0.0", "--port", "1433", "--database", "demo"]
