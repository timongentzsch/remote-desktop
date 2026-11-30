#!/bin/sh
# Uploads a file through the real client over a link of limited speed with a deep queue, as a home uplink has,
# and prints each second the page's delay and the upload's rate: an upload should take the link without making
# keys and clicks wait behind it. Arguments: the link's speed in Mbit/s (default 40), its round trip in ms
# (default 20), and the file's size in MB (default 100).
cd "$(dirname "$0")"
. ./network.sh
rate=${1:-40}; rtt=${2:-20}; size=${3:-100}
serve "video full"
browser
# The client's side sends at the link's speed into a queue that holds seconds of it; both sides delay.
shape rd-rate-client "ethtool -K eth0 tso off gso off >/dev/null && tc qdisc replace dev eth0 root netem delay $((rtt / 2))ms rate ${rate}mbit limit 10000" || exit 1
shape rd-rate-host "tc qdisc replace dev eth0 root netem delay $((rtt / 2))ms limit 10000" || exit 1
listening
docker exec rd-rate-client sh -c "head -c ${size}000000 /dev/urandom >/tmp/upload.bin && mkdir -p /tmp/down"
printf 'link %s Mbit/s, round trip %s ms, %s MB:\n' "$rate" "$rtt" "$size"
docker exec rd-rate-client timeout 300 node files-check.mjs https://rd-rate-host:8765/ /tmp/down /tmp/upload.bin |
  grep -o "^ *[0-9]* [^|]*| delay [0-9]* ms | [^·]*· [0-9.]* [kM]B/s" | sed 's/^\( *[0-9]*\).*| delay/\1 delay/'
clean
