FROM rust:1-slim AS builder
WORKDIR /app

COPY Cargo.toml ./
COPY migrations ./migrations
COPY src ./src

RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/phantomless /usr/local/bin/phantomless

ENV BIND_ADDR=0.0.0.0:3000 \
    DATABASE_URL=sqlite:///data/phantomless.db?mode=rwc \
    RUST_LOG=phantomless=info

VOLUME ["/data"]
EXPOSE 3000

ENTRYPOINT ["phantomless"]
