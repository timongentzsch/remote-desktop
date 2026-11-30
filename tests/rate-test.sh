#!/bin/sh
# Runs a session over a shaped link and prints what the bitrate did, second by second.
# Arguments: congestion control of the host (cubic or bbr), round trip in ms, moving or still,
# then the link's phases as "seconds:Mbit/s ..." (default "20:50 30:2 30:50"), then the queue's length in ms
# that the slow link buffers before it drops (default 100), then extra login settings as JSON members. With
# RELAY=1 in the environment a relay stands between the two, and it is the relay's way to the client that is shaped.
cd "$(dirname "$0")"
. ./network.sh
cc=$1; rtt=$2; content=$3; phases=${4:-20:50 30:2 30:50}; queue=${5:-100}
serve $content --sysctl net.ipv4.tcp_congestion_control=$cc
shaped=rd-rate-host
if [ -n "$RELAY" ]; then
  shaped=rd-rate-relay
  docker run -d --name rd-rate-relay --network rd-rate -v "$PWD":/test -w /test rd-test-net python3 bridge.py relay rd-rate-host >/dev/null
fi
total=0; for phase in $phases; do total=$((total + ${phase%%:*})); done
first=${phases%% *}
link() { shape $shaped "tc qdisc replace dev eth0 root tbf rate $1mbit burst 32kb latency ${queue}ms"; }
link ${first##*:}
sleep 7
echo "${RELAY:+behind a relay, }host: $(docker exec rd-rate-host cat /proc/sys/net/ipv4/tcp_congestion_control), round trip $rtt ms, $content screen, link $phases (s:Mbit/s), queue $queue ms"
# The client runs a second longer than the phases: its line for a second comes once that second is over.
login="{\"password\":\"\",$6\"fps\":\"60\"}"
docker run -d --name rd-rate-client --network rd-rate --cap-add NET_ADMIN -e HOST=$shaped -e RATE=1 -v "$PWD":/test -w /test rd-test-net \
  sh -c "tc qdisc replace dev eth0 root netem delay ${rtt}ms limit 100000; exec python3 wsclient.py '$login' $((total + 1)) /tmp/out.flv" >/dev/null
at=0
for phase in $phases; do
  [ $at -gt 0 ] && link ${phase##*:} && echo "link ${phase##*:} Mbit/s from second $at"
  sleep ${phase%%:*}; at=$((at + ${phase%%:*}))
done
sleep 3
docker logs rd-rate-client 2>&1
docker logs rd-rate-host 2>&1 | grep -v "^$" | tail -3
clean
