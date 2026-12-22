#!/usr/bin/env bash
# Starts warden-worker's local Miniflare fixture (fake accounts, no Cloudflare login) on
# 127.0.0.1:18787 and waits until it answers. Run it from a COPY of warden-worker, never the
# real checkout: WARDEN_WORKER_DIR=/path/to/copy scripts/warden-fixture.sh
# Needs the copy to hold build/ (worker-build) and public/web-vault, and `npm ci --prefix tests` done.
# Stop it with: kill "$(cat "${WARDEN_FIXTURE_PID:-/tmp/warden-fixture.pid}")"
# and, where the system has no `python`, remove the shim beside the pid file:
# rm -rf "${WARDEN_FIXTURE_PID:-/tmp/warden-fixture.pid}.python"
set -euo pipefail
dir="${WARDEN_WORKER_DIR:?set WARDEN_WORKER_DIR to a copy of warden-worker}"
pidfile="${WARDEN_FIXTURE_PID:-/tmp/warden-fixture.pid}"
log="${WARDEN_FIXTURE_LOG:-/tmp/warden-fixture.log}"
cd "$dir"
if [ -e .git ]; then echo "refusing: $dir contains .git; use a copy made without it (rsync --exclude .git --exclude target)" >&2; exit 1; fi
command -v ss >/dev/null 2>&1 || { echo "ss (iproute2) is required" >&2; exit 1; }
# Before the shim is touched: a fixture already running keeps its own.
if ss -ltn | grep -q ':18787 '; then echo "port 18787 already in use" >&2; exit 1; fi
# The fixture calls `python`, also after it answers; some distros only ship `python3`. The shim
# lives beside the pid file as long as the fixture does; a failed start removes it.
if ! command -v python >/dev/null 2>&1; then
  command -v python3 >/dev/null 2>&1 || { echo "python or python3 is required" >&2; exit 1; }
  shim="$pidfile.python"; rm -rf "$shim"; mkdir -m 700 "$shim"; trap 'rm -rf "$shim"' EXIT
  ln -s "$(command -v python3)" "$shim/python"; export PATH="$shim:$PATH"
fi
# No remote call from Miniflare (the fixture needs no Cloudflare account).
export CLOUDFLARE_CF_FETCH_ENABLED=false
nohup node tests/org-worker.mjs >"$log" 2>&1 &
echo $! >"$pidfile"
for _ in $(seq 1 120); do
  kill -0 "$(cat "$pidfile")" 2>/dev/null || { cat "$log" >&2; echo "fixture exited" >&2; exit 1; }
  if curl -fsS http://127.0.0.1:18787/api/config >/dev/null 2>&1; then
    # Up: the shim stays for the fixture's lifetime.
    trap - EXIT
    echo "fixture ready (pid $(cat "$pidfile"))"; exit 0
  fi
  sleep 0.5
done
kill "$(cat "$pidfile")" 2>/dev/null || true
echo "fixture did not answer in 60 s" >&2; exit 1
