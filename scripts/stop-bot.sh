#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

files=(-f docker-compose.yml)
if [[ -f docker-compose.windows.yml ]]; then
  files+=(-f docker-compose.windows.yml)
fi

docker compose "${files[@]}" stop
