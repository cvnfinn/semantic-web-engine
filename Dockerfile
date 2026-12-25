# syntax=docker/dockerfile:1

FROM rust:1-slim-bookworm AS builder
WORKDIR /src

# Build dependencies
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin swe \
    && strip /src/target/release/swe \
    && cp /src/target/release/swe /usr/local/bin/swe

FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
    chromium \
    ca-certificates \
    fonts-liberation \
    fonts-noto-color-emoji \
    libnss3 \
    libgbm1 \
    libasound2 \
    dumb-init \
    curl \
    && rm -rf /var/lib/apt/lists/*

RUN useradd --create-home --uid 10001 --shell /usr/sbin/nologin swe \
    && mkdir -p /data \
    && chown -R swe:swe /data

COPY --from=builder /usr/local/bin/swe /usr/local/bin/swe

USER swe
WORKDIR /data

ENV SWE_CHROME_PATH=/usr/bin/chromium
ENV SWE_PUBLIC_BASE_URL=http://127.0.0.1:7331
ENV RUST_LOG=warn

EXPOSE 7331
VOLUME ["/data"]

HEALTHCHECK --interval=15s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:7331/health || exit 1

ENTRYPOINT ["/usr/bin/dumb-init", "--"]
CMD ["swe", "daemon", "--host", "0.0.0.0", "--port", "7331", "--data-dir", "/data", "--max-tabs", "100", "--backend", "auto"]
