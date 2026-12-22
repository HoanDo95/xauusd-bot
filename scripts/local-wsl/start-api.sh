#!/usr/bin/env bash
# Start the gold-signal-bot binary + Basic-auth Caddy proxy directly inside WSL.
# No Docker Desktop. API listens on 127.0.0.1:8090; Caddy on :8080 (Tailscale Funnel target).
set -euo pipefail
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
APP_DIR=/opt/xauusd
cd "$APP_DIR"
mkdir -p data logs

pid_running() {
  local file="$1" name="$2" pid
  [ -f "$file" ] || return 1
  pid="$(cat "$file" 2>/dev/null || true)"
  [ -n "$pid" ] || return 1
  kill -0 "$pid" 2>/dev/null || return 1
  [ "$(cat "/proc/$pid/comm" 2>/dev/null || true)" = "$name" ] || return 1
  return 0
}

set -a
. "$APP_DIR/runtime.env"
set +a
export EXNESS_BARS_PATH=/mnt/c/mt5-jason/MQL5/Files/xauusd_bars.json
export TZ=Asia/Ho_Chi_Minh
export RUST_LOG=warn

# This WSL VM clock can be offset from Windows UTC (host sync). When the caller
# passes XAUUSD_FAKETIME (e.g. "-25200s"), run only the bot under libfaketime so
# Utc::now()/schedule math match Windows UTC; timers keep real monotonic time.
FAKE_LIB=/usr/lib/x86_64-linux-gnu/faketime/libfaketime.so.1
if ! pid_running api.pid gold-signal-bot; then
  rm -f api.pid
  if [ -n "${XAUUSD_FAKETIME:-}" ] && [ -f "$FAKE_LIB" ]; then
    LD_PRELOAD="$FAKE_LIB" FAKETIME="$XAUUSD_FAKETIME" FAKETIME_DONT_FAKE_MONOTONIC=1 \
      nohup "$APP_DIR/gold-signal-bot" >> "$APP_DIR/logs/api.log" 2>&1 &
  else
    nohup "$APP_DIR/gold-signal-bot" >> "$APP_DIR/logs/api.log" 2>&1 &
  fi
  echo $! > api.pid
fi

if [ -f "$APP_DIR/Caddyfile" ] && [ -x /usr/bin/caddy ]; then
  if ! pid_running caddy.pid caddy; then
    rm -f caddy.pid
    # Caddy installs its own SIGHUP handler, so nohup alone does not protect it
    # when the short-lived WSL session closes. Start it in a detached session.
    if command -v setsid >/dev/null 2>&1; then
      setsid nohup /usr/bin/caddy run --config "$APP_DIR/Caddyfile" --adapter caddyfile </dev/null >> "$APP_DIR/logs/caddy.log" 2>&1 &
    else
      nohup /usr/bin/caddy run --config "$APP_DIR/Caddyfile" --adapter caddyfile </dev/null >> "$APP_DIR/logs/caddy.log" 2>&1 &
    fi
    echo $! > caddy.pid
    # Keep this short-lived WSL session alive briefly so Caddy finishes
    # initializing before the invoking wsl.exe exits.
    for _i in 1 2 3 4 5 6 7 8 9 10; do
      pid_running caddy.pid caddy && break
      sleep 0.2
    done
    sleep 1
  fi
fi
