# Stage 1: Build binary omniget-bot
# Catatan: Dockerfile ini HANYA membangun omniget-bot, TIDAK membangun omniget-cli.
# Binary omniget CLI harus disediakan/di-mount saat container dijalankan
# (misalnya: -v /path/ke/omniget:/usr/local/bin/omniget:ro atau lewat OMNIGET_BIN).
FROM rust:slim-bookworm AS builder

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock* ./
COPY src ./src

RUN cargo build --release --locked 2>/dev/null || cargo build --release

# Stage 2: Runtime image minimal dengan ffmpeg + yt-dlp
FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    ffmpeg \
    libssl3 \
    python3 \
    && curl -fsSL https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp -o /usr/local/bin/yt-dlp \
    && chmod a+rx /usr/local/bin/yt-dlp \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m -u 10001 botuser \
    && mkdir -p /data/downloads \
    && chown -R botuser:botuser /data

COPY --from=builder /app/target/release/omniget-bot /usr/local/bin/omniget-bot

USER botuser
WORKDIR /data

ENV OMNIGET_BIN=/usr/local/bin/omniget
ENV DOWNLOAD_DIR=/data/downloads
ENV RUST_LOG=omniget_bot=info

# Mount binary omniget CLI ke /usr/local/bin/omniget (atau atur OMNIGET_BIN) saat menjalankan container.
ENTRYPOINT ["/usr/local/bin/omniget-bot"]
