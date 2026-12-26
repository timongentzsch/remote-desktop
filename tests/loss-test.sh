#!/bin/sh
# Full-screen 60 fps video. Use a named profile or RTT, loss, duration and jitter (see README).
# LOSS accepts a netem loss model. TCP disables WebTransport. SET and TELL run in the page.
cd "$(dirname "$0")" || exit 1
cc=${1:-cubic}
limit=250
seed_offset=4103
seconds=${3:-20}
case "$2" in
  edge) down='delay 11ms 2ms rate 35mbit'; up='delay 9ms 1ms rate 8mbit';;
  lan) down='delay 2ms 1ms'; up='delay 1ms';;
  jitter) down='delay 20ms 13ms loss 0.3%'; up='delay 9ms 5ms loss 0.1%';;
  upstream) down='delay 18ms 2ms loss 0.1%'; up='delay 46ms 15ms loss 4% rate 1200kbit';;
  cellular) down='delay 52ms 16ms loss 1% rate 8mbit'; up='delay 37ms 11ms loss 0.4% rate 1500kbit';;
  burst) down='delay 37ms 6ms loss gemodel 0.5% 20%'; up='delay 20ms 3ms loss 0.3%';;
  slow) down='delay 40ms 5ms rate 700kbit'; up='delay 30ms 3ms rate 400kbit';;
  reorder) down='delay 30ms 25ms'; up='delay 20ms 5ms';;
  long) down='delay 93ms 14ms loss 0.8% rate 12mbit'; up='delay 67ms 7ms loss 0.5% rate 2mbit';;
  *[!0-9]*|'') echo "Expected lan, edge, jitter, upstream, cellular, burst, slow, reorder, long or RTT in ms" >&2; exit 2;;
  *)
    limit=10000
    down="delay $(($2 / 2))ms ${5:-0}ms loss ${LOSS:-$3%}"
    up=$down
    seconds=${4:-20}
    ;;
esac
case $SEED in 0?*|*[!0-9]*) echo "Use a decimal SEED without leading zeros" >&2; exit 2;; esac
. ./network.sh
trap clean EXIT
serve "video full" --sysctl net.ipv4.tcp_congestion_control="$cc"
browser
# Keep packets separate and ordered under jitter. Use different random streams in each direction.
impair() {
  shape "$1" "ethtool -K eth0 tso off gso off gro off >/dev/null &&
    tc qdisc replace dev eth0 root handle 1: netem $2 limit $limit ${3:+seed $3} &&
    tc qdisc add dev eth0 parent 1:1 pfifo limit $limit" || exit 1
}
impair rd-rate-host "$down" "$SEED"
impair rd-rate-client "$up" "${SEED:+$((SEED + seed_offset))}"
listening
echo "$cc down [$down] up [$up]${SEED:+ seed $SEED}"
docker exec ${DETAIL:+-e DETAIL=1} ${TELL:+-e TELL="$TELL"} -e SET="settings.chroma.value = \"420\"; ${TCP:+window.WebTransport = undefined; }$SET" rd-rate-client node late-check.mjs https://rd-rate-host:8765/ "$seconds"
