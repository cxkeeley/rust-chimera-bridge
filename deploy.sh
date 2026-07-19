#!/usr/bin/env bash
set -euo pipefail

# =============================================================================
# Chimera Bridge (Rust) — Deploy Script
# Builds release binary, then deploys via docker compose
# =============================================================================

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

BRIDGE_PORT="${1:-57123}"
export BRIDGE_PORT

echo "=========================================="
echo " Chimera Bridge (Rust) — Deploy"
echo " Port: $BRIDGE_PORT"
echo "=========================================="

# ── Step 1: Build release binary ────────────────────────────────────────────
echo ""
echo "[1/2] Building release binary..."
cargo build --release 2>&1 | tail -5
echo "  ✅ Release binary built"

# ── Step 2: Deploy with docker compose ──────────────────────────────────────
echo ""
echo "[2/2] Deploying with docker compose..."
docker compose up -d --build

echo ""
echo "=========================================="
echo " ✅ Deploy complete!"
echo "    Service:  rust-chimera-bridge"
echo "    Port:     $BRIDGE_PORT"
echo "    Status:"
sleep 1
docker ps --filter "name=rust-chimera-bridge" --format "    {{.Names}} — {{.Status}} — Ports: {{.Ports}}"
echo ""
echo "    Test: curl -s http://localhost:$BRIDGE_PORT/v1/status"
echo "=========================================="
