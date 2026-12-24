#!/bin/sh
# Offline installer. Keep this wrapper alongside install.sh.
# Usage: sudo ./install-linux.sh [BINARY_PATH] [BEARER_TOKEN] [BIND_ADDR]
set -eu

binary="${1:-./fleetd}"
if [ ! -f "$binary" ]; then
  echo "Error: fleetd binary not found at $binary" >&2
  exit 1
fi

# Share the systemd stop, rollback and health checks with the release installer.
exec sh "$(dirname "$0")/install.sh" --local-binary "$binary" --token "${2:-}" --bind "${3:-tailscale:9470}"
