#!/bin/sh
# Several clients at once and in turn. All get video; where the GPU encodes, one of them at a time has it.
. ./desktop.sh
sway_up 'output * resolution 1920x1080' 'exec foot -F sh -c "while :; do date; sleep 0.1; done"'
host_up
viewer() { python3 wsclient.py '{"password":""}' $1 /tmp/$2.flv | grep -o "first video after [0-9.None]* s, [0-9]* ws messages" | sed "s/^/$2: /"; }
viewer 7 first &
first=$!
sleep 1.5
viewer 3 second
viewer 2 third-while-first-still-watches
wait $first
viewer 1 fourth-after-all-left
cat /tmp/host.log
