FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY ./target/release/chimera-bridge /app/chimera-bridge

# Log directory (mounted as a volume from docker-compose)
RUN mkdir -p /app/logs

EXPOSE 57123

CMD ["/app/chimera-bridge"]
