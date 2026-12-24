#!/bin/bash
# Foreground fallback: restart after 2 s. Bind to loopback unless BIND is set.
webui_dir=$(dirname -- "$0") || exit 1
cd -- "$webui_dir" || exit 1
export PATH="/opt/homebrew/bin:/usr/local/bin:$PATH"
export BIND="${BIND:-127.0.0.1}" PORT="${PORT:-4780}"
while true; do
  node server.mjs >> server.log 2>&1
  echo "[run.sh] server exited $? at $(date '+%F %T'); restarting" >> server.log
  sleep 2
done
