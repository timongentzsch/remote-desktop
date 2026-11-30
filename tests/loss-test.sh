#!/bin/sh
# Watches a full-screen video at 60 frames a second through the real client, over a link that delays and loses
# packets, and prints how late its frames were drawn (see late-check.mjs).
# Arguments: the congestion control the host's system starts connections on (cubic or bbr), round trip in ms,
# loss in percent, seconds, and by how many ms the delay swings (default 0). With DETAIL set in the
# environment, the frames are also told second by second; with TCP set, the browser has no UDP to take; SET
# holds JavaScript that chooses settings in the page before the session begins, TELL an expression whose value
# is printed at the end. LOSS replaces the loss with netem's own words for it, such as "gemodel 1% 30%" for
# loss in runs (a run begins with 1% likelihood and ends with 30%, about 3% lost in runs of three).
cd "$(dirname "$0")"
. ./network.sh
cc=$1; rtt=$2; loss=$3; seconds=${4:-20}; swing=${5:-0}
serve "video full" --sysctl net.ipv4.tcp_congestion_control=$cc
browser
# Each end delays and loses what it sends. Packets go out one by one for this: handed over as one large
# segment, a whole burst would be lost or kept together. The queue behind the delay keeps them in order where
# the delay swings.
for end in rd-rate-host rd-rate-client; do
  shape $end "ethtool -K eth0 tso off gso off >/dev/null && tc qdisc replace dev eth0 root handle 1: netem delay $((rtt / 2))ms ${swing}ms loss ${LOSS:-$loss%} limit 10000 && tc qdisc add dev eth0 parent 1:1 pfifo limit 10000" || exit 1
done
listening
printf '%-5s round trip %3s ms%s, loss %s: ' $cc $rtt "${5:+ swinging by $swing}" "${LOSS:-$loss%}"
# Without WebTransport in the page, video stays on TCP. Frames are asked for in 4:2:0, whose lateness can be told.
docker exec ${DETAIL:+-e DETAIL=1} ${TELL:+-e TELL="$TELL"} -e SET="settings.chroma.value = \"420\"; ${TCP:+window.WebTransport = undefined; }$SET" rd-rate-client node late-check.mjs https://rd-rate-host:8765/ $seconds
clean
