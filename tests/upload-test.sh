#!/bin/sh
# Uploads a file through the real client over a link of limited speed with a deep queue, as a home uplink has,
# and prints each second the page's delay and the upload's rate: an upload should take the link without making
# keys and clicks wait behind it. Arguments: the link's speed in Mbit/s (default 40), its round trip in ms
# (default 20), and the file's size in MB (default 100).
cd "$(dirname "$0")"
rate=${1:-40}; rtt=${2:-20}; size=${3:-100}
clean() { docker rm -f rd-upload-host rd-upload-client >/dev/null 2>&1; }
clean
docker network inspect rd-rate >/dev/null 2>&1 || docker network create rd-rate >/dev/null
docker run -d --name rd-upload-host --network rd-rate --cap-add SYS_NICE --device /dev/uinput \
  -v "$PWD":/test rd-test-sway ./serve-video.sh full >/dev/null || exit 1
docker run -d --name rd-upload-client --network rd-rate -e CHROME=/usr/bin/chromium -e CHROME_FLAGS="--no-sandbox --disable-gpu" \
  -v "$PWD":/test -w /test rd-test-chrome sleep 1000 >/dev/null || exit 1
# The client's side sends at the link's speed into a queue that holds seconds of it; both sides delay.
docker run --rm --network container:rd-upload-client --cap-add NET_ADMIN rd-test-net sh -c \
  "ethtool -K eth0 tso off gso off >/dev/null && tc qdisc replace dev eth0 root netem delay $((rtt / 2))ms rate ${rate}mbit limit 10000" || exit 1
docker run --rm --network container:rd-upload-host --cap-add NET_ADMIN rd-test-net sh -c \
  "tc qdisc replace dev eth0 root netem delay $((rtt / 2))ms limit 10000" || exit 1
until docker exec rd-upload-host python3 -c "import socket; socket.create_connection(('127.0.0.1', 8765), 1)" 2>/dev/null; do sleep 1; done
sleep 3
docker exec rd-upload-client sh -c "head -c ${size}000000 /dev/urandom >/tmp/upload.bin && mkdir -p /tmp/down"
printf 'link %s Mbit/s, round trip %s ms, %s MB:\n' "$rate" "$rtt" "$size"
docker exec rd-upload-client timeout 300 node files-check.mjs https://rd-upload-host:8765/ /tmp/down /tmp/upload.bin |
  grep -o "^ *[0-9]* [^|]*| delay [0-9]* ms | [^·]*· [0-9.]* [kM]B/s" | sed 's/^\( *[0-9]*\).*| delay/\1 delay/'
clean
