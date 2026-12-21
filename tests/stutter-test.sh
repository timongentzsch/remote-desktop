#!/bin/sh
# Records actual received/decoded frames during idle -> drag -> scroll over UDP against a headless Sway desktop
# running motion-window.py, then encodes realtime and 0.25x slow-motion MP4s with frame/PTS overlay.
# Usage: ./stutter-test.sh <tag> [out_dir]
set -e
cd "$(dirname "$0")"
. ./network.sh

tag=${1:-baseline}
out=${2:-/tmp/rd-stutter-out}
mkdir -p "$out"

cat > /tmp/rd-stutter-serve.sh <<'EOF'
#!/bin/sh
set -e
mkdir -p "$XDG_RUNTIME_DIR" "$HOME/.config/remote-desktop"
[ -e /dev/uinput ] || mkfifo /dev/uinput
. ./desktop.sh
xvfb_up 1920x1080
export DISPLAY=:1
openbox >/tmp/wm.log 2>&1 &
/bench/testinput >/tmp/testinput.log 2>&1 &
sleep 1
python3 /test/motion-window.py --geometry 1920x1080+0+0 >/tmp/motion.log 2>&1 &
sleep 2
host_ready
exec env LD_PRELOAD=/bench/events.so ./remote-desktop serve 0.0.0.0:8765
EOF
chmod +x /tmp/rd-stutter-serve.sh

docker run -d --name rd-rate-host --network rd-rate \
  --cap-add SYS_NICE \
  -v "$PWD":/test -v /tmp/rd-stutter-serve.sh:/test/rd-stutter-serve.sh:ro \
  -w /test rd-lab:drag-loss ./rd-stutter-serve.sh >/dev/null

listening
browser

echo "=== Recording ${tag} ==="
docker exec -e KBPS="${KBPS:-8000}" -e UDP="${UDP:-1}" -e CHROMA="${CHROMA:-auto}" \
  -e SIZE="${SIZE:-host}" -e WHEEL_STEP="${WHEEL_STEP:-120}" \
  -e IDLE_MS="${IDLE_MS:-5500}" -e DRAG_MS="${DRAG_MS:-6000}" -e SCROLL_MS="${SCROLL_MS:-5000}" \
  -e OUT_WEBM="/tmp/${tag}.webm" -e OUT_JSON="/tmp/${tag}.json" \
  rd-rate-client node stutter-record.mjs https://rd-rate-host:8765/

docker cp "rd-rate-client:/tmp/${tag}.webm" "$out/${tag}.webm"
docker cp "rd-rate-client:/tmp/${tag}.json" "$out/${tag}.json"

echo "=== Host log ==="
docker logs rd-rate-host 2>&1 | tail -20 || true

clean
rm -f /tmp/rd-stutter-serve.sh

if [ -s "$out/${tag}.webm" ] && command -v ffmpeg >/dev/null 2>&1; then
  ffmpeg -v error -y -i "$out/${tag}.webm" \
    -c:v libx264 -crf 18 -preset veryfast -pix_fmt yuv420p \
    "$out/${tag}_realtime.mp4"
  ffmpeg -v error -y -i "$out/${tag}.webm" \
    -vf "setpts=4*PTS,drawtext=text='frame %{n}  pts %{pts\:hms}':x=16:y=16:fontsize=24:fontcolor=yellow:box=1:boxcolor=black@0.6" \
    -c:v libx264 -crf 18 -preset veryfast -pix_fmt yuv420p \
    "$out/${tag}_slowmo.mp4"
  ls -lh "$out/${tag}.webm" "$out/${tag}_realtime.mp4" "$out/${tag}_slowmo.mp4" "$out/${tag}.json"
else
  echo "Skipped ffmpeg conversion (webm missing or ffmpeg unavailable)"
  ls -lh "$out/${tag}.json"
fi
