#!/usr/bin/env bash
# Optional live smoke test for a machine with an X11 or Wayland display.
#
# It starts Thandy with an isolated HOME/XDG data directory, waits for the
# single-instance socket, forwards a real IPC command from a second process and
# then stops the app. This validates GUI startup, SQLite initialization, the
# Unix socket server and command forwarding without touching the user's data.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

BINARY="${1:-${CARGO_TARGET_DIR:-$HOME/target-thandy}/debug/thandy-desktop}"
if [[ ! -x "$BINARY" ]]; then
    echo "SKIP: binary not found at $BINARY (build with cargo build -p thandy-desktop)" >&2
    exit 0
fi
CTL="$(dirname "$BINARY")/thandy-ctl"
if [[ ! -x "$CTL" ]]; then
    echo "SKIP: hotkey client not found at $CTL (build with cargo build -p thandy-ctl)" >&2
    exit 0
fi
if [[ -z "${DISPLAY:-}" && -z "${WAYLAND_DISPLAY:-}" ]]; then
    echo "SKIP: no DISPLAY or WAYLAND_DISPLAY is set" >&2
    exit 0
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/thandy-gui-smoke.XXXXXX")"
APP_LOG="$WORK/app.log"
export HOME="$WORK/home"
export XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_CONFIG_HOME="$WORK/home/.config"
export XDG_CACHE_HOME="$WORK/home/.cache"
mkdir -p "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME"

APP_PID=""
cleanup() {
    if [[ -n "$APP_PID" ]] && kill -0 "$APP_PID" 2>/dev/null; then
        kill "$APP_PID" 2>/dev/null || true
        wait "$APP_PID" 2>/dev/null || true
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

"$BINARY" --background >"$APP_LOG" 2>&1 &
APP_PID=$!

SOCKET="$XDG_DATA_HOME/thandy/thandy.sock"
for _ in $(seq 1 100); do
    if [[ -S "$SOCKET" ]]; then
        break
    fi
    if ! kill -0 "$APP_PID" 2>/dev/null; then
        echo "FAIL: Thandy exited before creating its socket" >&2
        cat "$APP_LOG" >&2
        exit 1
    fi
    sleep 0.1
done

if [[ ! -S "$SOCKET" ]]; then
    echo "FAIL: single-instance socket was not created at $SOCKET" >&2
    cat "$APP_LOG" >&2
    exit 1
fi

if ! "$CTL" toggle-clipboard-history >>"$APP_LOG" 2>&1; then
    echo "FAIL: second instance could not forward an IPC command" >&2
    cat "$APP_LOG" >&2
    exit 1
fi

if [[ ! -f "$XDG_DATA_HOME/thandy/thandy.sqlite3" ]]; then
    echo "FAIL: SQLite database was not created" >&2
    cat "$APP_LOG" >&2
    exit 1
fi

echo "PASS: GUI started, SQLite initialized and IPC forwarding succeeded"
