#!/usr/bin/env bash
set -euo pipefail

# =============================================================================
# Chimera Bridge (Rust) — Deploy Script
# Builds release binary, creates Docker image, runs on port 57124
# =============================================================================

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

BRIDGE_PORT="${1:-57124}"
IMAGE_NAME="chimera-bridge-rust:latest"
CONTAINER_NAME="chimera-bridge-rust"

echo "=========================================="
echo " Chimera Bridge (Rust) — Deploy"
echo " Port: $BRIDGE_PORT"
echo "=========================================="

# ── Step 1: Build release binary ────────────────────────────────────────────
echo ""
echo "[1/4] Building release binary..."
cargo build --release 2>&1 | tail -5
echo "  ✅ Release binary built"

# ── Step 2: Build Docker image ──────────────────────────────────────────────
echo ""
echo "[2/4] Building Docker image..."
docker build -t "$IMAGE_NAME" -f Dockerfile . 2>&1 | tail -3
echo "  ✅ Docker image built: $IMAGE_NAME"

# ── Step 3: Stop existing container if running ──────────────────────────────
echo ""
echo "[3/4] Stopping existing container..."
if docker ps -q --filter "name=$CONTAINER_NAME" | grep -q .; then
    docker stop "$CONTAINER_NAME" 2>/dev/null || true
    docker rm "$CONTAINER_NAME" 2>/dev/null || true
    echo "  ✅ Stopped existing container"
else
    echo "  ⏭️  No existing container running"
fi

# ── Step 4: Run new container ───────────────────────────────────────────────
echo ""
echo "[4/4] Starting container on port $BRIDGE_PORT..."
docker run -d \
    --name "$CONTAINER_NAME" \
    -p "$BRIDGE_PORT":57124 \
    --restart unless-stopped \
    --env-file .env \
    -e PORT=57124 \
    "$IMAGE_NAME"

echo ""
echo "=========================================="
echo " ✅ Deploy complete!"
echo "    Container: $CONTAINER_NAME"
echo "    Port:      $BRIDGE_PORT (host) → 57124 (container)"
echo "    Status:"
sleep 1
docker ps --filter "name=$CONTAINER_NAME" --format "    {{.Names}} — {{.Status}} — Ports: {{.Ports}}"
echo ""
echo "    Test: curl -s http://localhost:$BRIDGE_PORT/v1/status"
echo "=========================================="
