#!/usr/bin/env bash
# Updates this machine's RustyClaude daemon: pulls the branch this checkout follows and,
# if anything changed, rebuilds and restarts it. Keeps the address, port and token.
# Run hourly by rustyclaude-update.timer, by the app's "Update" button, or by hand.
#
# Usage: ./deploy/update-daemon.sh [--force]   (--force: rebuild even if up to date)
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || { [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"; }
CONF_DIR="$HOME/.config/rustyclaude"
mkdir -p "$CONF_DIR"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"

# One update at a time (timer and button can overlap).
exec 9>"$CONF_DIR/update.lock"
flock -n 9 || { echo "An update is already running."; exit 0; }

git fetch -q origin
UPSTREAM="$(git rev-parse '@{u}')"
if [ "$(git rev-parse HEAD)" = "$UPSTREAM" ] && [ "${1:-}" != --force ]; then
  echo "Up to date ($(git rev-parse --short HEAD))."
  exit 0
fi
# Only fast-forwards: local changes on this machine are never overwritten.
if ! git merge -q --ff-only "$UPSTREAM"; then
  echo "Can't update: this checkout has local changes or commits. Resolve them in $PWD."
  exit 1
fi
echo "Building $(git rev-parse --short HEAD)…"
cargo build -q --release -p rustyclaude-daemon

# The unit file may predate options this version relies on: rewrite it with the saved
# address and port (no questions asked).
./deploy/install-daemon.sh --unit-only >/dev/null
systemctl --user daemon-reload
systemctl --user enable --now rustyclaude-update.timer >/dev/null 2>&1 || true

# Don't cut off a session move: the sign-in in progress lives in the daemon's memory.
for _ in $(seq 90); do [ -e "$CONF_DIR/login-active" ] || break; sleep 10; done
echo "Restarting the daemon."
systemctl --user daemon-reload
systemctl --user restart rustyclaude
