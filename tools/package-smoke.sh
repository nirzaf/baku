#!/usr/bin/env bash
# package-smoke.sh <extracted-prefix>: bounded smoke test of a FINAL extracted
# release package, using only the shipped binaries/libraries.
#
# Runs in a fresh home/runtime/state under a temp dir, with developer library
# overrides removed and runtime search paths restricted to the extracted
# prefix, for at most BAKU_SMOKE_TIMEOUT seconds per step (default 600).
# Sequence: version, (passive) doctor, create session, run a script, save,
# reopen, render a small CPU image and verify its dimensions, exchange MCP
# initialize/list/call messages, shut down. Guaranteed cleanup on exit.
set -uo pipefail

prefix=${1:?usage: package-smoke.sh <extracted-prefix>}
ba="$prefix/bin/ba"
[ -x "$ba" ] || { echo "smoke: no executable ba at $ba" >&2; exit 2; }
timeout_s=${BAKU_SMOKE_TIMEOUT:-600}

tmp=$(mktemp -d "${TMPDIR:-/tmp}/baku-smoke.XXXXXX") || exit 1

export HOME="$tmp/home"
export BAKU_RUNTIME_DIR="$tmp/runtime"
export BAKU_STATE_DIR="$tmp/state"
export BAKU_CONFIG="$tmp/config.json"
unset BAKU_EDIT_LIB_DIR BAKU_LIB_DIR BAKU_GPU BAKU_SESSION BAKU_SOCKET \
  LD_LIBRARY_PATH DYLD_LIBRARY_PATH DYLD_FALLBACK_LIBRARY_PATH \
  DYLD_IMAGE_SUFFIX 2>/dev/null || true
export PATH="$prefix/bin:/usr/bin:/bin:/usr/local/bin"
mkdir -p "$HOME" "$BAKU_RUNTIME_DIR" "$BAKU_STATE_DIR"

# run_bounded <seconds> <cmd...>: timeout(1) when present, else a portable
# background+deadline watchdog (macOS has no timeout by default).
run_bounded() {
  local secs=$1; shift
  if command -v timeout >/dev/null 2>&1; then
    timeout "$secs" "$@"
    return $?
  fi
  "$@" &
  local pid=$! waited=0 rc=0
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$waited" -ge "$secs" ]; then
      echo "smoke: step timed out after ${secs}s: $*" >&2
      kill -9 "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
      return 124
    fi
    sleep 1
    waited=$((waited + 1))
  done
  wait "$pid" || rc=$?
  return "$rc"
}

cleanup() {
  run_bounded 15 "$ba" --session smoke session.shutdown --json '{}' >/dev/null 2>&1 || true
  if [ -z "${BAKU_SMOKE_KEEP:-}" ]; then rm -rf "$tmp"; else echo "smoke: kept $tmp"; fi
}
trap cleanup EXIT

step() {
  local name=$1; shift
  echo "smoke: $name"
  if ! run_bounded "$timeout_s" "$@" >"$tmp/$name.out" 2>"$tmp/$name.err"; then
    echo "smoke: step $name FAILED" >&2
    sed 's/^/  stdout: /' "$tmp/$name.out" >&2
    sed 's/^/  stderr: /' "$tmp/$name.err" >&2
    exit 1
  fi
  sed 's/^/  /' "$tmp/$name.out" | head -5
}

step version "$ba" --version
step doctor "$ba" doctor --json
grep -q '"protocol_version"' "$tmp/doctor.out" || { echo "smoke: doctor report lacks protocol_version" >&2; exit 1; }

step reset "$ba" --session smoke session.reset --json '{"width":64,"height":64,"samples":1}'
step script "$ba" --session smoke script.run --json '{"code":"const s = await ba.scene.inspect({}); return s.objects.length;"}'
step save "$ba" --session smoke session.save --json "{\"path\":\"$tmp/scene.blend\"}"
[ -s "$tmp/scene.blend" ] || { echo "smoke: saved scene missing or empty" >&2; exit 1; }

step reopen "$ba" --session smoke session.open --json "{\"path\":\"$tmp/scene.blend\"}"
grep -q 'object_count' "$tmp/reopen.out" || { echo "smoke: reopen did not report objects" >&2; exit 1; }

step render "$ba" --session smoke render.frame --json "{\"path\":\"$tmp/out.png\",\"preset\":\"eevee_fast\",\"width\":64,\"height\":64}"
[ -s "$tmp/out.png" ] || { echo "smoke: rendered PNG missing or empty" >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "smoke: python3 required to verify PNG dimensions" >&2; exit 1; }
python3 - "$tmp/out.png" <<'PY'
import struct, sys
with open(sys.argv[1], "rb") as f:
    header = f.read(24)
assert header[:8] == b"\x89PNG\r\n\x1a\n", "not a PNG"
width, height = struct.unpack(">II", header[16:24])
assert (width, height) == (64, 64), f"unexpected dimensions {width}x{height}"
print(f"smoke: PNG {width}x{height} verified")
PY

echo "smoke: mcp"
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"package-smoke","version":"0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"session_ping","arguments":{"session":"smoke"}}}' \
  | run_bounded 60 "$ba" --session smoke --no-start mcp >"$tmp/mcp.out" 2>"$tmp/mcp.err" || true
grep -q 'protocolVersion' "$tmp/mcp.out" || { echo "smoke: MCP initialize failed" >&2; sed 's/^/  /' "$tmp/mcp.out" "$tmp/mcp.err" >&2; exit 1; }
grep -q 'pong' "$tmp/mcp.out" || { echo "smoke: MCP session_ping did not answer" >&2; sed 's/^/  /' "$tmp/mcp.out" "$tmp/mcp.err" >&2; exit 1; }

step shutdown "$ba" --session smoke session.shutdown --json '{}'
echo "SMOKE PASS ($prefix)"
