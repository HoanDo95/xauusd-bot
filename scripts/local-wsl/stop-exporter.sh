#!/usr/bin/env bash
# Stop the Rust Exness API exporter cleanly.
set -u
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
APP_DIR=/opt/xauusd
cd "$APP_DIR" 2>/dev/null || exit 0

stop_pid_file() {
  local file="$1"
  if [ -f "$file" ]; then
    local pid
    pid="$(cat "$file" 2>/dev/null || true)"
    if [ -n "${pid:-}" ] && kill -0 "$pid" 2>/dev/null; then
      kill -TERM "$pid" 2>/dev/null || true
      local i=0
      while [ "$i" -lt 20 ] && kill -0 "$pid" 2>/dev/null; do
        sleep 0.25
        i=$((i + 1))
      done
      kill -KILL "$pid" 2>/dev/null || true
    fi
    rm -f "$file"
  fi
}

stop_pid_file exporter.pid
# Fallback: stop a leftover exporter that was started outside the pid file.
pkill -TERM -f '^/opt/xauusd/exness_api_exporter' 2>/dev/null || true
