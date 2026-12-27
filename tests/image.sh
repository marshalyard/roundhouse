#!/usr/bin/env bash
# Checks the container image: builds it, unless one is named, and calls the example in it.
set -euo pipefail

cd "$(dirname "$0")/.."
image=${1:-}
if [ -z "$image" ]; then
  image=roundhouse:test
  docker build -q -t "$image" . >/dev/null
fi

name=roundhouse-test-$$
work=$(mktemp -d)
cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker volume rm "$name" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $1" >&2
  docker logs "$name" >&2 2>&1 || true
  exit 1
}

# In a container too, so that this needs nothing but Docker.
docker run --rm -u "$(id -u):$(id -g)" -e CARGO_TARGET_DIR=/out \
  -v "$PWD/examples/order-total:/src:ro" -v "$work:/out" -w /src rust:1-bookworm sh -c \
  'rustup -q target add wasm32-wasip2 && cargo build -q --release --locked --target wasm32-wasip2'
mkdir "$work/config"
cp "$work/wasm32-wasip2/release/order-total.wasm" "$work/config/"
cat >"$work/config/config.yaml" <<YAML
functions:
  order-total: { runtime: wasm, component: /etc/roundhouse/order-total.wasm }
YAML
chmod 755 "$work" "$work/config"
chmod 644 "$work/config/"*

start() {
  docker run -d --name "$name" -p 127.0.0.1::8090 -v "$work/config:/etc/roundhouse:ro" \
    -v "$name:/var/lib/roundhouse" --read-only --cap-drop ALL "$image" >/dev/null
  url=http://$(docker port "$name" 8090/tcp | head -1)
  for _ in $(seq 100); do
    curl -sf "$url/readyz" >/dev/null 2>&1 && return
    sleep 0.2
  done
  fail "never became ready"
}

call() { curl -s "$url/functions/order-total" -d '{"items":[{"price":5,"quantity":3}]}'; }
took() { curl -s "$url/metrics" | sed -n 's/^roundhouse_prepare_seconds{.*} //p'; }

stop() {
  docker stop -t 30 "$name" >/dev/null
  code=$(docker inspect -f '{{.State.ExitCode}}' "$name")
  [ "$code" = 0 ] || fail "exited with $code when stopped"
  docker rm "$name" >/dev/null
}

start
user=$(docker inspect -f '{{.Config.User}}' "$image")
case "$user" in "" | 0 | 0:* | root*) fail "runs as root" ;; esac
[ "$(call)" = '{"total":15}' ] || fail "the function answered: $(call)"
compiling=$(took)
stop

# The compiled function is on the volume.
start
[ "$(call)" = '{"total":15}' ] || fail "after a restart the function answered: $(call)"
loading=$(took)
awk "BEGIN { exit !($loading < $compiling) }" || fail "compiled again: $compiling s, then $loading s"
stop

size=$(docker image inspect -f '{{.Size}}' "$image")
echo "OK: $image, $((size / 1000000)) MB, user $user, compiled in $compiling s, loaded in $loading s"
