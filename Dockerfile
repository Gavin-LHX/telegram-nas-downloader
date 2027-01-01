FROM rust:1-slim-bookworm AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock* ./
COPY assets ./assets
COPY src ./src

RUN cargo build --release --bin telegram-nas

FROM debian:bookworm-slim AS runtime

ENV MALLOC_ARENA_MAX=2
ENV RUST_LOG=info

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/telegram-nas /usr/local/bin/telegram-nas

VOLUME ["/data", "/downloads"]
EXPOSE 8080

CMD ["telegram-nas", "-c", "/data/config.yaml", "web"]
