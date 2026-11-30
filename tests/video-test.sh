#!/bin/sh
# Plays a video on a headless desktop and watches it through the real client in a browser, over a link of a
# given speed. Prints what the client shows second by second, then what the host did. The picture the client
# shows at the end is saved as video-shot.jpg.
# Arguments: full or window (see serve.sh), the link in Mbit/s (0 = unshaped), seconds.
cd "$(dirname "$0")"
. ./network.sh
kind=$1; link=${2:-0}; seconds=${3:-20}
serve "video $kind"
[ "$link" != 0 ] && shape rd-rate-host "tc qdisc replace dev eth0 root tbf rate ${link}mbit burst 32kb latency 100ms"
# The first run makes the video, which takes a while; the host listens once the desktop is up.
listening
browser
ticks() { docker exec rd-rate-host sh -c 'awk "{ print \$14 + \$15 }" /proc/$(pidof remote-desktop)/stat'; }
before=$(ticks)
docker exec -e SHOT=/test/video-shot.jpg rd-rate-client node page-check.mjs https://rd-rate-host:8765/ $seconds 2>&1 |
  grep -v "^page:\|^connect:" | sed -E "s/ \| (Auto|no screen choice)[^|]*//g; s/SLOW: This connection carries about ([0-9.]+) Mbit.s[^|]*/slow link notice/" | cut -c1-150
echo "host process used $(( ($(ticks) - before) / seconds ))% of one core"
docker logs rd-rate-host 2>&1 | grep -v "^$" | sort | uniq -c | cut -c1-120
clean
