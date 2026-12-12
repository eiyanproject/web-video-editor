# Production image. Multi-stage so the runtime carries no Rust toolchain.
FROM rust:1-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock* ./
COPY src ./src
RUN cargo build --release

FROM debian:bookworm-slim
LABEL org.opencontainers.image.title="web-video-editor"
# cifs-utils -> mount.cifs for SMB shares configured in the UI
# ffmpeg     -> probing and export, from Phase 1 onward
RUN apt-get update \
 && apt-get install -y --no-install-recommends cifs-utils ffmpeg ca-certificates \
 && rm -rf /var/lib/apt/lists/*

COPY --from=build /app/target/release/veditor-api /usr/local/bin/veditor-api

ENV VEDITOR_CONFIG=/config/settings.json \
    VEDITOR_BIND=0.0.0.0:8080
EXPOSE 8080
# Runs as root on purpose: the API mounts the SMB shares with mount.cifs (CAP_SYS_ADMIN in docker-compose.yml).
# nosemgrep: dockerfile.security.missing-user.missing-user
CMD ["veditor-api"]
