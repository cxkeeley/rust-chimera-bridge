FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY ./target/release/chimera-bridge /app/chimera-bridge

ARG BRIDGE_PORT=57123
EXPOSE ${BRIDGE_PORT}

CMD ["/app/chimera-bridge"]
