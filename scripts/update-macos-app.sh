#!/usr/bin/env sh
# FleetStats verified macOS updater (updates /Applications/FleetStats.app if installed,
# otherwise updates headless launchd fleetd via install.sh).
# Verifies SHA-256 checksum, Apple Developer ID signature, and Team ID (8Z6Q2LZ77W).

set -eu

REPO="${FLEETSTATS_REPO:-erskingardner/fleet-stats}"
EXPECTED_TEAM="8Z6Q2LZ77W"
APP_DEST="/Applications/FleetStats.app"

if [ ! -d "$APP_DEST" ]; then
  echo "==> ${APP_DEST} not found; updating headless launchd fleetd..."
  exec sh -c "curl -fsSL --proto '=https' --tlsv1.2 'https://raw.githubusercontent.com/${REPO}/main/scripts/install.sh' | sh"
fi

BASE_URL="https://github.com/${REPO}/releases/latest/download"
TMP_DIR="$(mktemp -d)"
MOUNT_DIR="${TMP_DIR}/mnt"
chmod 0700 "$TMP_DIR"
mkdir -p "$MOUNT_DIR"

cleanup() {
  hdiutil detach "$MOUNT_DIR" -force >/dev/null 2>&1 || true
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

echo "==> Downloading FleetStats.dmg & SHA256SUMS.txt..."
curl -fsSL --proto '=https' --tlsv1.2 "${BASE_URL}/FleetStats.dmg" -o "${TMP_DIR}/FleetStats.dmg"
curl -fsSL --proto '=https' --tlsv1.2 "${BASE_URL}/SHA256SUMS.txt" -o "${TMP_DIR}/SHA256SUMS.txt"

echo "==> Verifying SHA-256 checksum..."
EXPECTED_SHA="$(awk '$2 == "FleetStats.dmg" || $2 == "*FleetStats.dmg" { print $1; exit }' "${TMP_DIR}/SHA256SUMS.txt")"
ACTUAL_SHA="$(shasum -a 256 "${TMP_DIR}/FleetStats.dmg" | awk '{ print $1 }')"
if [ -z "$EXPECTED_SHA" ] || [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
  echo "ERROR: SHA-256 checksum mismatch for FleetStats.dmg!" >&2
  exit 1
fi
echo "    Checksum OK (${ACTUAL_SHA})"

echo "==> Mounting FleetStats.dmg..."
hdiutil attach "${TMP_DIR}/FleetStats.dmg" -nobrowse -readonly -mountpoint "$MOUNT_DIR" >/dev/null

STAGED_APP="${TMP_DIR}/FleetStats.app"
ditto "${MOUNT_DIR}/FleetStats.app" "$STAGED_APP"
hdiutil detach "$MOUNT_DIR" -force >/dev/null

echo "==> Verifying Apple Developer ID signature & Team ID..."
codesign --verify --deep --strict "$STAGED_APP"
TEAM_ID="$(codesign -dvv "$STAGED_APP" 2>&1 | awk -F= '/^TeamIdentifier=/{print $2; exit}')"
if [ "$TEAM_ID" != "$EXPECTED_TEAM" ]; then
  echo "ERROR: Unexpected TeamIdentifier '${TEAM_ID}' (expected ${EXPECTED_TEAM})" >&2
  exit 1
fi
BUNDLE_ID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$STAGED_APP/Contents/Info.plist")"
[ "$BUNDLE_ID" = com.paper-robin.fleetstats ] || { echo "Unexpected bundle identifier" >&2; exit 1; }
NEW_VER="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "${STAGED_APP}/Contents/Info.plist" 2>/dev/null || echo 'latest')"
echo "    Signature OK (Team ${TEAM_ID}, v${NEW_VER})"

echo "==> Installing FleetStats v${NEW_VER} to ${APP_DEST}..."
pkill -TERM -x FleetStats 2>/dev/null || true
remaining=50
while pgrep -x FleetStats >/dev/null 2>&1; do
  [ "$remaining" -gt 0 ] || { echo "FleetStats did not stop, leaving it installed." >&2; exit 1; }
  sleep 0.2
  remaining=$((remaining - 1))
done

mode=user
if [ ! -w "/Applications" ] || [ ! -w "$APP_DEST" ]; then mode=sudo; fi
helper="$STAGED_APP/Contents/Resources/apply-macos-update.sh"
if [ -f "$helper" ]; then
  /bin/sh "$helper" 0 "$STAGED_APP" "$APP_DEST" "$mode"
else
  # Releases before the launch handshake can only acknowledge open(1).
  replace() {
    if [ "$mode" = sudo ]; then sudo "$@"; else "$@"; fi
  }
  previous="$APP_DEST.previous-$(uuidgen)"
  replace mv "$APP_DEST" "$previous"
  if replace mv "$STAGED_APP" "$APP_DEST" && open "$APP_DEST"; then
    replace rm -rf "$previous"
  else
    if [ -d "$APP_DEST" ]; then replace mv "$APP_DEST" "$TMP_DIR/failed.app"; fi
    replace mv "$previous" "$APP_DEST"
    open "$APP_DEST"
    exit 1
  fi
fi
echo "Done! FleetStats updated to v${NEW_VER}."
