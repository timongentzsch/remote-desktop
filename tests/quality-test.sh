#!/bin/sh
# Shows a detailed still picture on a headless sway output and measures how close the stream gets to it.
# Arguments: bitrate in kbit/s, seconds to watch, extra login settings as JSON members (e.g. '"chroma":"444"').
. ./desktop.sh
width=1920 height=1080
size=${width}x${height}
ffmpeg -v error -y -f lavfi -i "testsrc2=size=$size,noise=alls=12:allf=u" -frames:v 1 /tmp/picture.png
sway_up "output * resolution $size bg /tmp/picture.png fill"
host_up
grim /tmp/truth.png
python3 wsclient.py "{\"password\":\"\",\"bitrate\":$1,$3\"fps\":\"60\"}" $2 /tmp/out.flv
grep encoding /tmp/host.log
# the last frame of the stream against the screenshot; one twice as high carries full colour detail stacked
rows=$(ffprobe -v error -select_streams v:0 -show_entries stream=height -of csv=p=0 /tmp/out.flv)
if [ "$rows" = "$((height * 2))" ]; then
  # Keep only the final frame, without duplicating frames to fill gaps between refinements. A stream that began
  # with reduced colour had half the rows, to which ffmpeg would shrink the later frames.
  ffmpeg -v error -i /tmp/out.flv -fps_mode passthrough -vf "scale=$width:$rows" -f rawvideo -pix_fmt yuvj420p - | tail -c $((width * height * 3)) >/tmp/last.yuv
  python3 unstack.py "$width" "$height" /tmp/last.yuv /tmp/last444.yuv
  ffmpeg -v error -y -f rawvideo -pix_fmt yuvj444p -s "$size" -i /tmp/last444.yuv \
    -vf scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgb24 /tmp/last.png
else
  ffmpeg -v error -y -i /tmp/out.flv -fps_mode passthrough -update 1 /tmp/last.png
fi
ffmpeg -v info -i /tmp/last.png -i /tmp/truth.png -lavfi "[0:v]format=gbrp[a];[1:v]format=gbrp[b];[a][b]psnr" -f null - 2>&1 | grep -o "PSNR.*"
ffprobe -v error -select_streams v -show_entries packet=size -of csv=p=0 /tmp/out.flv | awk '{ n++; total += $1; if (n <= 3) first = first " " $1 } END { print n " frames, " int(total / 1024) " kB, first sizes:" first }'
