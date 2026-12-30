#!/usr/bin/env bash
set -euo pipefail

# Lightweight auto-updater for Chromebook (no Rust toolchain needed).
# Reads a GitHub fine-grained PAT (Contents: Read-only) from:
#   ~/.config/prediction-arb/github_token

REPO="${PRED_GH_REPO:-rehanmughal2008/prediction-arb}"
TAG="${PRED_GH_TAG:-chromebook-latest}"
APP_DIR="${PRED_APP_DIR:-$HOME/prediction-arb}"
TOKEN_FILE="${PRED_GH_TOKEN_FILE:-$HOME/.config/prediction-arb/github_token}"
SERVICE_NAME="${PRED_SERVICE_NAME:-prediction-arb.service}"
BIN_NAME="prediction-arb-linux-x86_64"

if [ ! -f "$TOKEN_FILE" ]; then
  echo "[$(date -Is)] Missing GitHub token at $TOKEN_FILE" >&2
  exit 1
fi
TOKEN="$(tr -d '\r\n ' < "$TOKEN_FILE")"
mkdir -p "$APP_DIR"

API_URL="https://api.github.com/repos/$REPO/releases/tags/$TAG"
AUTH=(-H "Authorization: Bearer $TOKEN" -H "X-GitHub-Api-Version: 2022-11-28")

RELEASE_JSON="$(curl -fsSL "${AUTH[@]}" -H "Accept: application/vnd.github+json" "$API_URL")"

asset_url() {
  local wanted="$1"
  python3 -c '
import json, sys
data = json.load(sys.stdin)
wanted = sys.argv[1]
for a in data.get("assets", []):
    if a.get("name") == wanted:
        print(a["url"])
        break
' "$wanted" <<< "$RELEASE_JSON"
}

COMMIT_URL="$(asset_url "build-commit.txt")"
BIN_URL="$(asset_url "$BIN_NAME")"
SHA_URL="$(asset_url "${BIN_NAME}.sha256")"

if [ -z "$COMMIT_URL" ] || [ -z "$BIN_URL" ] || [ -z "$SHA_URL" ]; then
  echo "[$(date -Is)] Release '$TAG' is missing expected assets." >&2
  exit 1
fi

REMOTE_COMMIT="$(curl -fsSL "${AUTH[@]}" -H "Accept: application/octet-stream" "$COMMIT_URL" | tr -d '\r\n ')"
LOCAL_COMMIT=""
if [ -f "$APP_DIR/.deployed-commit" ]; then
  LOCAL_COMMIT="$(tr -d '\r\n ' < "$APP_DIR/.deployed-commit")"
fi

if [ "$REMOTE_COMMIT" = "$LOCAL_COMMIT" ] && [ -x "$APP_DIR/prediction-arb" ]; then
  exit 0
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "[$(date -Is)] Updating $LOCAL_COMMIT -> $REMOTE_COMMIT"
curl -fsSL "${AUTH[@]}" -H "Accept: application/octet-stream" "$BIN_URL" -o "$TMP_DIR/$BIN_NAME"
curl -fsSL "${AUTH[@]}" -H "Accept: application/octet-stream" "$SHA_URL" -o "$TMP_DIR/${BIN_NAME}.sha256"

(cd "$TMP_DIR" && sha256sum -c "${BIN_NAME}.sha256")
chmod +x "$TMP_DIR/$BIN_NAME"
mv "$TMP_DIR/$BIN_NAME" "$APP_DIR/prediction-arb.new"
mv "$APP_DIR/prediction-arb.new" "$APP_DIR/prediction-arb"
echo "$REMOTE_COMMIT" > "$APP_DIR/.deployed-commit"

if systemctl --user list-unit-files "$SERVICE_NAME" >/dev/null 2>&1; then
  systemctl --user restart "$SERVICE_NAME"
  echo "[$(date -Is)] Restarted $SERVICE_NAME on $REMOTE_COMMIT"
else
  echo "[$(date -Is)] Binary updated to $REMOTE_COMMIT (service $SERVICE_NAME not installed yet)"
fi
