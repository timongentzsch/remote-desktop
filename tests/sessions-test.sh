#!/bin/sh
# Runs several sessions in a row against a headless sway and prints the host's memory after each.
. ./desktop.sh
sway_up 'output * resolution 1920x1080'
host_up
rss() { awk '/VmRSS/ { print $2 " kB" }' /proc/$(pidof remote-desktop)/status; }
echo "at start: $(rss)"
for i in $(seq 1 $1); do
  python3 wsclient.py "{\"password\":\"\",$2\"fps\":\"60\"}" ${3:-1.5} /tmp/out.flv | grep -o "first video after [0-9.]* s" | tr "\n" ","
  echo " then $(rss)"
done
sort /tmp/host.log | uniq -c
