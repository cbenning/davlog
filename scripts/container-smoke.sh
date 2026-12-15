#!/usr/bin/env bash
# Runs a built image the way compose.yaml does (read-only, no capabilities, your uid),
# writes and reads a file over WebDAV, stops the container, and checks that it exited
# cleanly with the write committed.
# Usage: scripts/container-smoke.sh <image>
set -eu

IMAGE=${1:?usage: scripts/container-smoke.sh <image>}
PORT=${PORT:-18091}
NAME=davlog-smoke-$$
WORK=$(mktemp -d)
HERE=$(cd "$(dirname "$0")/.." && pwd)
trap 'docker rm -f "$NAME" > /dev/null 2>&1; rm -rf "$WORK"' EXIT

fail=0
check() { # check <description> <command...>
  local what=$1; shift
  if "$@" > "$WORK/last.out" 2>&1; then echo "ok   $what"; else echo "FAIL $what"; tail -5 "$WORK/last.out"; fail=1; fi
}

mkdir "$WORK/data"
docker run -d --name "$NAME" \
  --read-only --cap-drop ALL --security-opt no-new-privileges:true \
  --user "$(id -u):$(id -g)" \
  -p "127.0.0.1:$PORT:8080" \
  -v "$WORK/data:/data" \
  -v "$HERE/config.docker.example.toml:/etc/davlog/davlog.toml:ro" \
  -e DAVLOG_PASSWORD=pw -e DAVLOG_BOOTSTRAP=init \
  "$IMAGE" > /dev/null

URL="http://127.0.0.1:$PORT"
for _ in $(seq 100); do curl -fs "$URL/healthz" > /dev/null && break; sleep 0.2; done
check "the server answers /healthz" curl -fs "$URL/healthz"

printf 'hello\n' > "$WORK/hello.md"
check "MKCOL creates a folder" curl -fs -u notes:pw -X MKCOL "$URL/smoke/"
check "PUT stores a file" curl -fs -u notes:pw -T "$WORK/hello.md" "$URL/smoke/hello.md"
check "GET returns it" sh -c "curl -fs -u notes:pw '$URL/smoke/hello.md' | diff - '$WORK/hello.md'"
check "a wrong password is refused" test "$(curl -s -o /dev/null -w '%{http_code}' -u notes:wrong "$URL/")" = 401

started=$(date +%s)
docker stop "$NAME" > /dev/null
echo "stopped in $(( $(date +%s) - started )) s"
check "the container exited with status 0" test "$(docker inspect -f '{{.State.ExitCode}}' "$NAME")" = 0
check "the container stopped well inside the grace period" test $(( $(date +%s) - started )) -lt 20
# The refused login above is the one warning this run is expected to log.
check "the log has no other warnings or errors" sh -c "! docker logs '$NAME' 2>&1 | grep -E ' (ERROR|WARN) ' | grep -v 'failed login'"

echo "--- git log"
git -C "$WORK/data" log --oneline
check "the upload was committed" sh -c "git -C '$WORK/data' log --format=%s | grep -q 'smoke/hello.md'"
check "the working tree is clean" test -z "$(git -C "$WORK/data" status --porcelain)"
exit $fail
