#!/bin/sh
# Starts the desktop and audio server, plays a tone into a null sink and records what a client receives.
. ./desktop.sh
session_up "$@"
pipewire-pulse >/tmp/pulse.log 2>&1 & sleep 1
pactl load-module module-null-sink sink_name=test >/dev/null
pactl set-default-sink test; pactl info | grep -E "Server Name|Default Sink"
sway_up
host_up
sox -n -r 48000 -c 2 /tmp/tone.wav synth 8 sine 440 sine 880 vol 0.5
# two seconds of silence, then the tone: left 440 Hz, right 880 Hz
(sleep 2; paplay /tmp/tone.wav) &
python3 wsclient.py '{"password":"","sound":"on"}' 7 /tmp/out.flv
python3 opus2ogg.py /tmp/out.flv.opus /tmp/out.ogg
ffmpeg -v error -y -i /tmp/out.ogg -c:a pcm_s16le /tmp/out.wav && python3 pitch.py /tmp/out.wav
echo "--- host log"; cat /tmp/host.log; pactl list short source-outputs | sed "s/^/still recording: /"
