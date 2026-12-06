# kiri-voiceops-server: the agent and its web dashboard.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p kiri-voiceops-server -p kiri-demo

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/kiri-voiceops-server /usr/local/bin/
COPY --from=build /src/target/release/kiri-demo /usr/local/bin/
ENV KIRI_WEB_LISTEN=0.0.0.0:8080 \
    KIRI_VOICEOPS_DB=/data/voiceops.db \
    KIRI_DOCKER_ENDPOINT=unix:///var/run/docker.sock
VOLUME /data
EXPOSE 8080 8787 9092
HEALTHCHECK --interval=30s --timeout=3s CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8080 && printf 'GET /healthz HTTP/1.0\\r\\n\\r\\n' >&3 && grep -q ok <&3"]
ENTRYPOINT ["kiri-voiceops-server"]
