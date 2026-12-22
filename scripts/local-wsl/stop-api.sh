#!/usr/bin/env bash
# Stop Caddy proxy + gold-signal-bot cleanly, then let the caller terminate WSL.
set -u
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
APP_DIR=/opt/xauusd
cd "$APP_DIR" 2>/dev/null || exit 0

stop_pid_file() {
  local file="$1"
  if [ -f "$file" ]; then
    local pid
    pid="$(cat "$file")"
    if kill -0 "$pid" 2>/dev/null; then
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

stop_pid_file caddy.pid
stop_pid_file api.pid
