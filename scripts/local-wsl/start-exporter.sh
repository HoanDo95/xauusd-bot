#!/usr/bin/env bash
# Start the read-only Exness Trading API exporter (Rust sidecar) inside WSL.
set -euo pipefail
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
APP_DIR=/opt/xauusd
cd "$APP_DIR"
mkdir -p logs

pid_running() {
  local file="$1" name="$2" pid
  [ -f "$file" ] || return 1
  pid="$(cat "$file" 2>/dev/null || true)"
  [ -n "$pid" ] || return 1
  kill -0 "$pid" 2>/dev/null || return 1
  [ "$(cat "/proc/$pid/comm" 2>/dev/null || true)" = "$name" ] || return 1
  return 0
}

if ! pid_running exporter.pid exness_api_expo; then
  rm -f exporter.pid
  ENV_FILE="${EXNESS_API_ENV_FILE:-/mnt/c/Users/HOAN DO/.exness/api.env}"
  CACHE_DIR="${EXNESS_API_CACHE_DIR:-/mnt/c/Users/HOAN DO/.exness}"
  OUT_DIR="${EXNESS_API_OUT_DIR:-/mnt/c/mt5-jason/MQL5/Files}"
  FAKE_LIB=/usr/lib/x86_64-linux-gnu/faketime/libfaketime.so.1
  if [ -n "${XAUUSD_FAKETIME:-}" ] && [ -f "$FAKE_LIB" ]; then
    setsid nohup env LD_PRELOAD="$FAKE_LIB" FAKETIME="$XAUUSD_FAKETIME" FAKETIME_DONT_FAKE_MONOTONIC=1 \
      "$APP_DIR/exness_api_exporter" --env="$ENV_FILE" --cache-dir="$CACHE_DIR" --out-dir="$OUT_DIR" \
      </dev/null >> "$APP_DIR/logs/exness_api_exporter.log" 2>&1 &
  else
    setsid nohup "$APP_DIR/exness_api_exporter" --env="$ENV_FILE" --cache-dir="$CACHE_DIR" --out-dir="$OUT_DIR" \
      </dev/null >> "$APP_DIR/logs/exness_api_exporter.log" 2>&1 &
  fi
  echo $! > exporter.pid
  for _i in 1 2 3 4 5 6 7 8 9 10; do
    pid_running exporter.pid exness_api_expo && break
    sleep 0.2
  done
  sleep 0.5
fi
