#!/bin/sh
# X11: a pointer that moves over a still screen must produce frames when it is painted into the picture, and a
# screen that changes size mid-session keeps streaming at the new size.
. ./desktop.sh
xvfb_up
xterm -geometry 120x40+100+100 -e sh -c 'ls -la /usr/bin | head -30; sleep 100' &
sleep 1
host_up
frames() { ffprobe -v error -select_streams v -show_entries packet=size -of csv=p=0 $1 | wc -l; }
move() { for i in $(seq 1 60); do xdotool mousemove $((300 + i * 5)) $((300 + i * 2)); sleep 0.05; done; }
(sleep 1; move) &
python3 wsclient.py '{"password":"","cursor":"yes","bitrate":8000}' 5 /tmp/a.flv >/dev/null; wait $!
echo "pointer painted, moving over a still screen: $(frames /tmp/a.flv) frames"
(sleep 1; move) &
python3 wsclient.py '{"password":"","bitrate":8000}' 5 /tmp/b.flv >/dev/null; wait $!
echo "pointer drawn by the client, same movement: $(frames /tmp/b.flv) frames"
xterm -geometry 100x30+50+50 -e sh -c 'while :; do date; sleep 0.2; done' 2>/dev/null &
echo "modes: $(xrandr | grep -o "^ *[0-9]*x[0-9]*" | tr -s ' \n' ' ')"
(sleep 2; xrandr --fb 1280x720 >/dev/null 2>&1; sleep 0.3; xdotool mousemove 5 5) &
python3 wsclient.py '{"password":"","bitrate":8000}' 7 /tmp/c.flv >/dev/null; wait $!
echo "sizes seen: $(ffprobe -v error -select_streams v -show_entries frame=width,height -of csv=p=0 /tmp/c.flv | uniq -c | tr '\n' ';')"
for i in $(seq 1 30); do python3 wsclient.py '{"password":"","sound":"on"}' 0.5 /tmp/d.flv >/dev/null; done
echo "after 30 more sessions: $(awk '/VmRSS/ { print $2 }' /proc/$(pidof remote-desktop)/status) kB, $(ls /proc/$(pidof remote-desktop)/fd | wc -l) open files, $(ls /proc/$(pidof remote-desktop)/task | wc -l) threads"
sort /tmp/host.log | uniq -c | cut -c1-170
