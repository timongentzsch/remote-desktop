#!/bin/sh
# Fills a headless desktop with fast-changing text and reports what the stream costs. With a pause between the
# changes they come in bursts, so that refinement starts and stops all the time.
# Arguments: sway, mutter, kwin or x11; bitrate in kbit/s; seconds to watch; extra login settings as JSON
# members; the pause in seconds, or "still" for a terminal that does not change.
. ./desktop.sh
if [ "$5" = still ]; then
  text='printf "\033[41m  red  \033[42m green \033[44m blue  \033[0m\n"; ls -la /usr/bin | head -30; sleep 1000'
else
  text="while :; do head -c 3000 /dev/urandom | base64 -w 0; ${5:+sleep $5;} done"
fi
case $1 in
sway) sway_up 'output * resolution 1920x1080' "exec foot -F sh -c '$text'" ;;
mutter|kwin)
  session_up "$@"; wayland_up $1
  foot -F sh -c "$text" >/tmp/foot.log 2>&1 &
  sleep 2 ;;
x11)
  xvfb_up
  xsetroot -solid "#203040"
  xterm -geometry 230x70+0+0 -e sh -c "$text" &
  sleep 1
  xdotool mousemove 400 300 ;;
esac
host_up
ticks() { awk '{ print $14 + $15 }' /proc/$(pidof remote-desktop)/stat; }
before=$(ticks)
python3 wsclient.py "{\"password\":\"\",\"bitrate\":$2,$4\"fps\":\"60\"}" $3 /tmp/out.flv
echo "host process used $(( ($(ticks) - before) / $3 ))% of one core"
cat /tmp/host.log
ffprobe -v error -select_streams v -show_entries stream=width,height,pix_fmt -of csv=p=0 /tmp/out.flv
ffprobe -v error -select_streams v -show_entries packet=size -of csv=p=0 /tmp/out.flv | awk -v seconds=$3 -v cap=$2 '{ n++; total += $1; if ($1 > biggest) biggest = $1 } END { printf "%d frames (%.0f fps), %.0f kbit/s of %d allowed, biggest frame %d kB\n", n, n / seconds, total * 8 / 1000 / seconds, cap, biggest / 1024 }'
case $1 in mutter|kwin) tail -3 /tmp/compositor.log | cut -c1-160 ;; esac
# Seeking past a resolution change can leave the decoder using the first configuration.
ffmpeg -v error -xerror -abort_on empty_output -i /tmp/out.flv -f null - && echo "the stream decodes to the end"
