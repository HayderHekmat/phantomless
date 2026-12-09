FROM rust:1-slim AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

# ponytail: debian-slim without Chromium (~85MB instead of ~1GB).
# Install `chromium` here if you need `mode=browser` inside the container.
FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/phantomless /usr/local/bin/phantomless
ENV BIND_ADDR=0.0.0.0:3000 DATA_DIR=/data
VOLUME ["/data"]
EXPOSE 3000
ENTRYPOINT ["phantomless"]
