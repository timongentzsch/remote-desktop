#!/bin/sh
# What a host says to its client when something is in its way: that it cannot control the desktop, where the
# container was not given the kernel's input device (no --device /dev/uinput), and why the picture stopped,
# when the compositor goes away under a session.
. ./desktop.sh
sway_up 'output * resolution 1280x720'
host_up
says="the host says\|first video\|server closed"
echo "the input device is $([ -e /dev/uinput ] && echo there || echo missing); a session of three seconds:"
python3 wsclient.py "" 3 /tmp/out.flv '["key",30,1]' '["key",30,0]' 2>&1 | grep "$says"
echo "a session whose compositor is ended after two seconds:"
(sleep 2; pkill -x sway) &
python3 wsclient.py "" 5 /tmp/out.flv 2>&1 | grep "$says"
sleep 1
grep "cannot control\|capture ended\|host exited" /tmp/host.log | cut -c1-150
