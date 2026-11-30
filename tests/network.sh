# Sourced by the tools that watch a host in one container (rd-rate-host) from a client in another
# (rd-rate-client), over a Docker network of their own.
clean() { docker rm -f rd-rate-host rd-rate-client rd-rate-relay >/dev/null 2>&1; }
clean
docker network inspect rd-rate >/dev/null 2>&1 || docker network create rd-rate >/dev/null
# The host's container: serve.sh's arguments as one, then Docker's options.
serve() {
  kind=$1; shift
  docker run -d --name rd-rate-host --network rd-rate --cap-add SYS_NICE --device /dev/uinput "$@" -v "$PWD":/test \
    rd-test-sway ./serve.sh $kind >/dev/null || exit 1
}
listening() {
  until docker exec rd-rate-host python3 -c "import socket; socket.create_connection(('127.0.0.1', 8765), 1)" 2>/dev/null; do sleep 1; done
  sleep 3
}
# The client's container, with Chrome for the .mjs checks, which are run in it with `docker exec`.
browser() {
  docker run -d --name rd-rate-client --network rd-rate -e CHROME=/usr/bin/chromium -e CHROME_FLAGS="--no-sandbox --disable-gpu" \
    -v "$PWD":/test -w /test rd-test-chrome sleep infinity >/dev/null || exit 1
}
# Runs a command in a container's network, as root of it: shape CONTAINER COMMAND.
shape() { docker run --rm --network container:$1 --cap-add NET_ADMIN rd-test-net sh -c "$2"; }
