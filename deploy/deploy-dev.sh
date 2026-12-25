#!/usr/bin/env sh
set -eu

# Deploy a development libre-nibbles binary to a rooted PF11 unit via SSH.
# Usage: ./deploy/deploy-dev.sh <host> [port]
# Environment variables:
#   PF11_HOST             Target host/IP (used if <host> arg is omitted)
#   SSH_KEY               Optional path to SSH identity file
#   PF11_PROTECTED_HOSTS  Optional comma/space-separated list of hosts to refuse

TARGET_HOST="${1:-${PF11_HOST:-}}"
TARGET_PORT="${2:-2222}"

if [ -z "$TARGET_HOST" ]; then
  echo "Usage: $0 <host> [port]" >&2
  echo "  or set PF11_HOST=<host> in the environment." >&2
  exit 1
fi

if [ -n "${PF11_PROTECTED_HOSTS:-}" ]; then
  OLD_IFS="$IFS"
  IFS=", 	"
  for protected in $PF11_PROTECTED_HOSTS; do
    if [ -n "$protected" ] && [ "$TARGET_HOST" = "$protected" ]; then
      IFS="$OLD_IFS"
      echo "REFUSING to deploy dev build to protected host $TARGET_HOST!" >&2
      exit 1
    fi
  done
  IFS="$OLD_IFS"
fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/armv7-unknown-linux-musleabihf/release/libre-nibbles"

if [ ! -f "$BIN" ]; then
  echo "Binary missing; run ./cross/build-armv7.sh first" >&2
  exit 1
fi

echo "==> Uploading binary to root@$TARGET_HOST:$TARGET_PORT:/tmp/libre-nibbles"
if [ -n "${SSH_KEY:-}" ]; then
  ssh -i "$SSH_KEY" -p "$TARGET_PORT" "root@$TARGET_HOST" \
    'killall libre-nibbles 2>/dev/null || true; sleep 1; cat > /tmp/libre-nibbles.new && chmod 755 /tmp/libre-nibbles.new && mv /tmp/libre-nibbles.new /tmp/libre-nibbles' < "$BIN"
  ssh -i "$SSH_KEY" -p "$TARGET_PORT" "root@$TARGET_HOST" '
    set -e
    /tmp/libre-nibbles --version
    # Note: BusyBox on PF11 has no nohup applet.
    /tmp/libre-nibbles --config /tmp/libre-nibbles.toml </dev/null >/tmp/libre-nibbles.log 2>&1 &
    sleep 2
    pidof libre-nibbles
  '
else
  ssh -p "$TARGET_PORT" "root@$TARGET_HOST" \
    'killall libre-nibbles 2>/dev/null || true; sleep 1; cat > /tmp/libre-nibbles.new && chmod 755 /tmp/libre-nibbles.new && mv /tmp/libre-nibbles.new /tmp/libre-nibbles' < "$BIN"
  ssh -p "$TARGET_PORT" "root@$TARGET_HOST" '
    set -e
    /tmp/libre-nibbles --version
    # Note: BusyBox on PF11 has no nohup applet.
    /tmp/libre-nibbles --config /tmp/libre-nibbles.toml </dev/null >/tmp/libre-nibbles.log 2>&1 &
    sleep 2
    pidof libre-nibbles
  '
fi
echo "==> Upload complete and started."
