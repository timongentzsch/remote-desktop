#!/bin/sh
# Watches a video through the real client while UDP between the two is cut off for a while and comes back: the
# video should go on over TCP meanwhile, and return to UDP after. Prints what the client shows second by second;
# the way the video takes is at the end of its bitrate.
# Arguments: the second at which UDP is cut off (default 8), and the one at which it comes back (default 18).
# GPU in the environment holds Docker's options that give the host a GPU to encode on.
cd "$(dirname "$0")"
. ./network.sh
off=${1:-8}; on=${2:-18}
serve "video full" $GPU
listening
browser
docker exec rd-rate-client node page-check.mjs https://rd-rate-host:8765/ $((on + 10)) 2>&1 |
  grep -v "^page:\|^connect:" | sed -E "s/ \| (Auto|no screen choice)[^|]*//g; s/ \| sound.*//" | cut -c1-110 &
shown=$!
# The client's end drops every UDP packet it would send: the host hears nothing more from it that way.
sleep $((off + 2))
shape rd-rate-client "tc qdisc add dev eth0 root handle 1: prio && tc filter add dev eth0 parent 1: protocol ip u32 match ip protocol 17 0xff action drop" || exit 1
sleep $((on - off))
shape rd-rate-client "tc qdisc del dev eth0 root"
wait $shown
docker logs rd-rate-host 2>&1 | grep -m1 encoding
clean
