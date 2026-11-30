#!/bin/sh
# Shows a detailed still picture on a headless sway output and measures how close the stream gets to it.
# Arguments: bitrate in kbit/s, seconds to watch, extra login settings as JSON members (e.g. '"chroma":"444"').
ffmpeg -v error -y -f lavfi -i "testsrc2=size=1920x1080,noise=alls=12:allf=u" -frames:v 1 /tmp/picture.png
printf 'output * resolution 1920x1080 bg /tmp/picture.png fill\n' > /tmp/sway.conf
WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 sway -c /tmp/sway.conf >/tmp/sway.log 2>&1 &
sleep 3
export WAYLAND_DISPLAY=wayland-1
./remote-desktop password --none >/dev/null
./remote-desktop serve 127.0.0.1:8765 >/tmp/host.log 2>&1 &
sleep 2
grim /tmp/truth.png
python3 wsclient.py "{\"password\":\"\",\"bitrate\":$1,$3\"fps\":\"60\"}" $2 /tmp/out.flv
grep encoding /tmp/host.log
# the last frame of the stream against the screenshot; one twice as high carries full colour detail stacked
ffmpeg -v error -y -i /tmp/out.flv -update 1 /tmp/last.png
size=$(ffprobe -v error -show_entries stream=width,height -of csv=p=0:s=x /tmp/last.png)
if [ "${size#*x}" = 2160 ]; then
  # Every frame, of which unstack.py takes the last, in full range as sent (yuv420p would be brought to TV range).
  ffmpeg -v error -y -i /tmp/out.flv -f rawvideo -pix_fmt yuvj420p /tmp/last.yuv
  python3 unstack.py 1920 1080 /tmp/last.yuv /tmp/last444.yuv
  ffmpeg -v error -y -f rawvideo -pix_fmt yuvj444p -s 1920x1080 -i /tmp/last444.yuv \
    -vf scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgb24 /tmp/last.png
fi
ffmpeg -v info -i /tmp/last.png -i /tmp/truth.png -lavfi "[0:v]format=gbrp[a];[1:v]format=gbrp[b];[a][b]psnr" -f null - 2>&1 | grep -o "PSNR.*"
ffprobe -v error -select_streams v -show_entries packet=size -of csv=p=0 /tmp/out.flv | awk '{ n++; total += $1; if (n <= 3) first = first " " $1 } END { print n " frames, " int(total / 1024) " kB, first sizes:" first }'
