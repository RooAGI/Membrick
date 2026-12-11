#!/usr/bin/env bash
# Check resident transports under a real macOS sandbox.
#
#   Case 1: IPC socket, loopback HTTP, the project file queue and the /tmp
#           file queue are all denied. The resident must exit with
#           "no usable resident transport" and never create
#           .membrick/runtime/workspace-owner.lock.
#   Case 2: Only the project file queue is allowed. The resident must keep
#           running and hold the owner lock.
#   Case 3: Only the /tmp file queue is allowed. A resident and a sandboxed
#           MCP client must exchange a request through
#           /tmp/membrick-<uid>/<project key>, and the client must not start
#           a second resident.
#
# Usage: scripts/check_resident_sandbox.sh [path-to-membrick-binary]
# Default binary: target/debug/membrick (build it with `cargo build --bin membrick`).
set -euo pipefail

if [[ "$(uname)" != "Darwin" ]] || ! command -v sandbox-exec >/dev/null; then
  echo "skip: needs macOS sandbox-exec" >&2
  exit 0
fi

repo="$(cd "$(dirname "$0")/.." && pwd)"
binary="${1:-$repo/target/debug/membrick}"
[[ -x "$binary" ]] || { echo "no Membrick binary at $binary" >&2; exit 2; }

work="$(mktemp -d)"
shared_parent="/private/tmp/membrick-$(id -u)"
resident_pid=""
projects=()
cleanup() {
  [[ -n "$resident_pid" ]] && kill "$resident_pid" 2>/dev/null || true
  # Each test project's folder in /tmp, named as Membrick names it.
  for project in "${projects[@]}"; do
    rm -rf "$shared_parent/$(project_key "$project")"
  done
  rm -rf "$work"
}
trap cleanup EXIT

project_key() {
  printf 'p-%s' "$(printf '%s' "$1" | shasum -a 256 | cut -c1-24)"
}

# A minimal project. The HTTP port is configured so HTTP is tried, then denied.
make_project() {
  local project="$work/$1"
  mkdir -p "$project/.membrick"
  project="$(cd "$project" && pwd -P)"
  cat > "$project/.membrick/server.toml" <<EOF
bind = "127.0.0.1:8080"
resident_http_bind = "127.0.0.1:18765"
resident_http_auto_port = false
project_root = "$project"
EOF
  echo "$project"
}

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }

start_resident() { # profile log
  (cd "$project" && exec sandbox-exec -f "$1" "$binary" --resident-server) > "$2" 2>&1 &
  resident_pid=$!
}

stop_resident() {
  kill "$resident_pid" 2>/dev/null || true
  wait "$resident_pid" 2>/dev/null || true
  resident_pid=""
}

# Case 1: every channel denied.
project="$(make_project all-denied)"; projects+=("$project")
cat > "$work/all-denied.sb" <<EOF
(version 1)
(allow default)
(deny network*)
(deny file-write* (subpath "$project/.membrick/runtime/requests"))
(deny file-write* (subpath "$shared_parent"))
EOF
set +e
(cd "$project" && perl -e 'alarm 60; exec @ARGV' \
  sandbox-exec -f "$work/all-denied.sb" "$binary" --resident-server) \
  > "$work/all-denied.log" 2>&1
status=$?
set -e
if [[ $status -eq 0 || $status -eq 142 ]]; then
  fail "case 1: resident did not exit with an error (status $status)"
fi
grep -q "no usable resident transport" "$work/all-denied.log" \
  || fail "case 1: missing 'no usable resident transport' message"
[[ ! -e "$project/.membrick/runtime/workspace-owner.lock" ]] \
  || fail "case 1: owner lock file was created"
echo "case 1 log:"
sed 's/^/  /' "$work/all-denied.log"

# Case 2: only the project file queue allowed.
project="$(make_project queue-only)"; projects+=("$project")
cat > "$work/queue-only.sb" <<EOF
(version 1)
(allow default)
(deny network*)
(deny file-write* (subpath "$shared_parent"))
EOF
start_resident "$work/queue-only.sb" "$work/queue-only.log"
sleep 5
if ! kill -0 "$resident_pid" 2>/dev/null; then
  fail "case 2: resident exited although the project file queue was allowed"
elif ! lsof -p "$resident_pid" 2>/dev/null | grep -q "workspace-owner.lock"; then
  fail "case 2: resident is running but does not hold the owner lock"
fi
grep -q "no usable resident transport" "$work/queue-only.log" \
  && fail "case 2: resident refused although the file queue was allowed"
stop_resident

# Case 3: only the /tmp file queue allowed, with a sandboxed MCP client.
project="$(make_project tmp-queue)"; projects+=("$project")
cat > "$work/tmp-queue.sb" <<EOF
(version 1)
(allow default)
(deny network*)
(deny file-write* (subpath "$project/.membrick/runtime/requests"))
EOF
start_resident "$work/tmp-queue.sb" "$work/tmp-queue.log"
for _ in $(seq 1 120); do
  grep -q "resident ready" "$work/tmp-queue.log" && break
  sleep 0.25
done
grep -q "file queue serving /tmp/membrick-" "$work/tmp-queue.log" \
  || fail "case 3: resident does not serve the /tmp file queue"
{
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"sandbox-check","version":"1"}}}' \
    '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
    '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"info","arguments":{}}}'
  sleep 6
} | (cd "$project" && perl -e 'alarm 60; exec @ARGV' \
  sandbox-exec -f "$work/tmp-queue.sb" "$binary" serve claude "$project") \
  > "$work/tmp-queue-client.out" 2> "$work/tmp-queue-client.err" || true
grep -q 'transport\\": \\"file-queue' "$work/tmp-queue-client.out" \
  || fail "case 3: the client's info call did not go through the file queue"
grep -q "started resident" "$work/tmp-queue-client.err" \
  && fail "case 3: the client started a second resident"
stop_resident

if [[ $failures -gt 0 ]]; then
  for log in queue-only.log tmp-queue.log tmp-queue-client.out tmp-queue-client.err; do
    echo "$log:"
    sed 's/^/  /' "$work/$log"
  done
  exit 1
fi
echo "PASS: unreachable resident refuses the owner lock; project queue and /tmp queue each work alone"
