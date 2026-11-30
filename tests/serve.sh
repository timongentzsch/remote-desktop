#!/bin/sh
# A desktop served to the container's network, for the tools that watch it from another container. Argument:
#   still, moving, scroll   headless sway with a terminal that stays still, shows fast-changing text, or scrolls
#   movingN                 fast-changing text for N seconds, then still
#   screens                 headless sway with two screens of different sizes, a terminal on the first
#   x11                     a headless X server with a terminal on it; the pointer starts on the desktop
#   video full|window       headless sway playing a video with sound: it fills the screen at 60 frames a second,
#                           or is a 720p window at 30 over a terminal
. ./desktop.sh
noise='while :; do head -c 3000 /dev/urandom | base64 -w 0; done'
case $1 in
moving) sway_up 'output * resolution 1920x1080' "exec foot -F sh -c \"$noise\"" ;;
moving*) sway_up 'output * resolution 1920x1080' "exec foot -F sh -c \"timeout ${1#moving} sh -c '$noise'; sleep 100000\"" ;;
scroll) sway_up 'output * resolution 1920x1080' 'exec foot -F sh -c "while :; do ls -lR /usr/lib 2>/dev/null | while read line; do echo \"\$line\"; sleep 0.004; done; done"' ;;
screens)
  sway_up 'output HEADLESS-1 resolution 1920x1080 position 0 0' 'exec foot -F sh -c "ls -la /usr/bin; sleep 100000"'
  swaymsg create_output >/dev/null && swaymsg output HEADLESS-2 resolution 1280x720 position 1920 0 >/dev/null ;;
x11)
  xvfb_up 1280x720
  xsetroot -solid "#203040" -cursor_name left_ptr
  xterm -geometry 80x24+100+100 -e sh -c "ls -la /usr/bin | head -20; sleep 100000" &
  sleep 1
  xdotool mousemove 1000 600 ;;
video)
  session_up "$@"
  clip=/test/video-$2.mkv
  if [ ! -s $clip ]; then  # made once: a zoom into a fractal, detailed and moving all over, with a tone
    [ "$2" = full ] && size=1920x1080:rate=60 || size=1280x720:rate=30
    ffmpeg -v error -y -f lavfi -i "mandelbrot=size=$size" -f lavfi -i "sine=frequency=440:sample_rate=48000" -t 20 \
      -c:v libx264 -preset ultrafast -crf 14 -pix_fmt yuv420p -c:a libopus -ac 2 $clip
  fi
  pipewire-pulse >/tmp/pulse.log 2>&1 & sleep 1
  pactl load-module module-null-sink sink_name=test >/dev/null; pactl set-default-sink test
  sway_up 'output * resolution 1920x1080' 'for_window [app_id="mpv"] floating enable' 'exec foot sh -c "ls -la /usr/bin; sleep 100000"'
  [ "$2" = full ] && place=--fs || place=--geometry=1280x720
  mpv --really-quiet --vo=wlshm --loop $place $clip >/tmp/mpv.log 2>&1 & ;;
*) sway_up 'output * resolution 1920x1080' 'exec foot -F sh -c "ls -l /usr/bin; sleep 100000"' ;;
esac
./remote-desktop password --none >/dev/null
exec ./remote-desktop serve 0.0.0.0:8765
