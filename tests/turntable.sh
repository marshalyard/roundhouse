#!/usr/bin/env bash
# Checks functions in containers with a real turntable, its gate and Docker. The function is an image that
# somebody else made. Takes the image of roundhouse, or builds it. Needs Linux and Docker 28.
set -euo pipefail

cd "$(dirname "$0")/.."
image=${1:-}
if [ -z "$image" ]; then
  image=roundhouse:test
  docker build -q -t "$image" . >/dev/null
fi
turntable=ghcr.io/marshalyard/turntable:0.3.0
# For several processors, so the right one has to be chosen.
function=traefik/whoami:v1.11.0
# It has a program that calls others.
caller=busybox:1.37

name=roundhouse-yard
work=$(mktemp -d)
instances() { docker ps -aq --filter label=marshalyard.turntable=$name; }
cleanup() {
  docker rm -f $name $name-turntable $name-gate $name-registry >/dev/null 2>&1 || true
  instances | xargs -r docker rm -f >/dev/null
  docker network ls -q --filter label=marshalyard.turntable=$name | xargs -r docker network rm >/dev/null
  docker network rm $name $name-gate >/dev/null 2>&1 || true
  docker volume rm $name $name-data >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $1" >&2
  for one in $name $name-turntable $name-gate; do
    echo "--- $one" >&2
    docker logs $one >&2 || true
  done
  exit 1
}

# The platform's own network, where the registry has a name. The engine finds it at an address.
docker network create $name >/dev/null
docker network create $name-gate >/dev/null
docker run -d --name $name-registry --network $name --network-alias registry -p 127.0.0.1:5000:5000 \
  registry:3 >/dev/null
# It is also what a function may call, as the owner allows it.
docker network connect --alias api $name-gate $name-registry
for _ in $(seq 50); do
  curl -sf http://127.0.0.1:5000/v2/ >/dev/null && break
  sleep 0.2
done
docker buildx imagetools create -t 127.0.0.1:5000/shop/who:v1 "$function" >/dev/null 2>&1
docker buildx imagetools create -t 127.0.0.1:5000/shop/caller:v1 "$caller" >/dev/null 2>&1
caller=$(docker buildx imagetools inspect 127.0.0.1:5000/shop/caller:v1 --format '{{.Manifest.Digest}}')
digest=$(docker buildx imagetools inspect 127.0.0.1:5000/shop/who:v1 --format '{{.Manifest.Digest}}')

cat >"$work/turntable.yaml" <<YAML
name: $name
registries: { "registry:5000": "127.0.0.1:5000" }
networks: 10.216.0.0/16
gate: { container: $name-gate, allow_internal: ["http://api:5000"] }
YAML
cat >"$work/config.yaml" <<YAML
turntable: {}
registries: { "registry:5000": { plain_http: true } }
functions:
  who:
    runtime: container
    component: registry:5000/shop/who@$digest
    timeout: 30s
    env: { WHOAMI_NAME: shop }
    container: { command: ["--port", "8080"], idle_after: 5s }
  lost:
    runtime: container
    component: registry:5000/shop/who@$digest
    container: { command: ["--no-such-flag"] }
  caller:
    runtime: container
    component: registry:5000/shop/caller@$caller
    allow_http: ["http://api:5000", "http://$name-registry:5000"]
    container:
      command:
        - sh
        - -c
        - |
          mkdir /tmp/www
          for url in http://api:5000/v2/ http://$name-registry:5000/v2/ http://other.example/; do
            wget -T 3 -qO- \$url >>/tmp/www/index.html || echo no >>/tmp/www/index.html
          done
          exec httpd -f -p \$PORT -h /tmp/www
YAML
chmod 755 "$work"
chmod 644 "$work/"*

safe=(--read-only --cap-drop ALL --security-opt no-new-privileges -v "$name:/run/turntable")
socket=/var/run/docker.sock
docker run -d --name $name-turntable "${safe[@]}" --network none -v $socket:$socket \
  --group-add "$(stat -c %g $socket)" -v "$work/turntable.yaml:/etc/turntable/config.yaml:ro" \
  $turntable >/dev/null
docker run -d --name $name-gate "${safe[@]}" --network $name-gate --sysctl net.ipv4.ip_forward=0 \
  -v "$work/turntable.yaml:/etc/turntable/config.yaml:ro" $turntable gate /etc/turntable/config.yaml >/dev/null
docker run -d --name $name "${safe[@]}" --network $name -p 127.0.0.1::8090 \
  -v "$work/config.yaml:/etc/roundhouse/config.yaml:ro" -v $name-data:/var/lib/roundhouse "$image" >/dev/null
url=http://$(docker port $name 8090/tcp | head -1)
ready() {
  for _ in $(seq 150); do
    curl -sf "$url/readyz" >/dev/null 2>&1 && return
    sleep 0.2
  done
  fail "never became ready: $(curl -s "$url/readyz")"
}
ready
docker exec $name /usr/local/bin/roundhouse check /etc/roundhouse/config.yaml || fail "check refuses it"

logged() {
  for _ in $(seq 25); do
    docker logs $name 2>&1 | grep "$1" >/dev/null && return
    sleep 0.2
  done
  return 1
}
[ -z "$(instances)" ] || fail "something runs before it is called"
call() { curl -s -o "$work/answer" -w '%{http_code} %{time_total}\n' "$@"; }
read -r status first < <(call "$url/functions/who/orders?a=b" -H 'ce-id: 7' -d hello)
[ "$status" = 200 ] || fail "the first call got $status: $(cat "$work/answer")"
for line in "Name: shop" "POST /orders?a=b HTTP/1.1" "Ce-Id: 7"; do
  grep -qF "$line" "$work/answer" || fail "no \`$line\` in: $(cat "$work/answer")"
done
for _ in $(seq 100); do
  read -r status time < <(call "$url/functions/who")
  [ "$status" = 200 ] || fail "a later call got $status"
  echo "$time"
done | sort -n >"$work/times"
later=$(sed -n 50p "$work/times")
[ "$(instances | wc -l)" = 1 ] || fail "not one instance"

# It is killed in the middle of a call.
call "$url/functions/who?wait=25s" >"$work/killed" &
sleep 1
began=$SECONDS
docker kill "$(instances)" >/dev/null
wait $!
[ "$(cut -d' ' -f1 "$work/killed")" = 500 ] || fail "a call to a killed instance got $(cat "$work/killed")"
[ $((SECONDS - began)) -lt 10 ] || fail "its caller waited for the whole time"
logged "it ended with code 137" || fail "the log does not say why"
read -r status _ < <(call "$url/functions/who")
[ "$status" = 200 ] || fail "after that, a call got $status"

read -r status _ < <(call "$url/functions/lost")
[ "$status" = 503 ] || fail "a function that cannot start got $status"
logged "function/lost instance=[0-9a-f]*: .*flag" || fail "the log does not have its output"

# Four at once need four, and when nobody calls there are none.
empty() {
  for _ in $(seq 100); do
    [ -z "$(instances)" ] && return
    sleep 0.2
  done
  fail "instances are left although nobody calls"
}
for number in 1 2 3 4; do
  curl -s -o /dev/null -w '%{http_code}\n' "$url/functions/who?wait=2s" >"$work/together$number" &
done
sleep 1.5
[ "$(instances | wc -l)" = 4 ] || fail "not four instances for four calls"
wait
[ "$(sort -u "$work"/together*)" = 200 ] || fail "four calls at once got $(cat "$work"/together*)"
empty
for _ in 1 2 3; do
  read -r status time < <(call "$url/functions/who")
  [ "$status" = 200 ] || fail "after being idle, a call got $status"
  echo "$time"
  empty
done | sort -n >"$work/cold"
cold=$(sed -n 2p "$work/cold")

# It calls what it may, and nothing else, even if it is allowed something internal.
read -r status _ < <(call "$url/functions/caller")
[ "$status" = 200 ] || fail "a function that calls others got $status"
[ "$(tr -d '\n' <"$work/answer")" = "{}nono" ] || fail "it called others, and got $(cat "$work/answer")"
logged "function/caller level=error instance=[0-9a-f]*: refused a request to http://$name-registry:5000, as it is not" || fail "no word of what is internal"
logged "function/caller level=error instance=[0-9a-f]*: refused a request to http://other.example, which is not" || fail "no word of what is not allowed"

memory=$(docker stats --no-stream --format '{{.MemUsage}}' $name)
docker stop -t 30 $name >/dev/null
code=$(docker inspect -f '{{.State.ExitCode}}' $name)
[ "$code" = 0 ] || fail "exited with $code when stopped"
[ -z "$(instances)" ] || fail "instances are left"

echo "OK: first call ${first} s, after being idle ${cold} s (median of 3), later ones ${later} s (median), roundhouse has $memory"
