#!/bin/sh
# Clipboard sharing in both directions: text, an image and files. Argument: sway, kwin, mutter or x11.
. ./desktop.sh
case $1 in
sway) session_up "$@"; sway_up ;;
kwin) session_up "$@"; wayland_up kwin ;;
mutter)
  session_up "$@"; wayland_up mutter
  foot -F sh -c "while :; do date; sleep 0.5; done" >/tmp/foot.log 2>&1 &
  sleep 1 ;;
x11)
  xvfb_up
  xterm -geometry 120x40+100+100 -e sh -c 'ls -la /usr/bin | head -30; sleep 100' 2>/dev/null &
  sleep 1 ;;
esac
host_up
# The desktop's clipboard: `copy [TYPE]` copies its input, `paste [TYPE]` writes what is pasted.
if [ $1 = sway ] || [ $1 = kwin ]; then
  copy() { wl-copy ${1:+--type "$1"}; }
  paste() { timeout 3 wl-paste ${1:+--type "$1"}; }
else
  # Applications reach GNOME's clipboard through the X server Mutter runs: its Wayland seat has no keyboard,
  # which Wayland clipboard tools need.
  [ $1 = mutter ] && export DISPLAY=:0 XAUTHORITY=$(ls $XDG_RUNTIME_DIR/.mutter-Xwaylandauth.* | head -1)
  # An image goes in instalments (INCR): it is larger than X hands over at once.
  copy() { xclip -selection clipboard ${1:+-t "$1"} -i; }
  paste() { timeout 3 xclip -selection clipboard -o ${1:+-t "$1"}; }
fi
pasted() { paste "$@" 2>&1 | tr '\n' ' '; }

printf 'on the desktop before anyone connected' | copy; sleep 0.5
(sleep 2; echo "pasted on the desktop after the client copied: $(pasted)"
 [ $1 = x11 ] && echo "forms offered to a pasting application: $(pasted TARGETS)"
 sleep 1; printf 'copied on the desktop: äöü' | copy) &
python3 wsclient.py '{"password":""}' 6 /tmp/a.flv '["clipboard", "from the client: grüße 123", 0]' | grep "clipboard\|first video"; wait $!
echo "pasted on the desktop after the session: $(pasted)"
# A client copies over what was copied on the desktop.
python3 wsclient.py '{"password":""}' 2 /tmp/a.flv '["clipboard", "second text from the client", 0]' | grep "clipboard"
echo "pasted on the desktop after a second session: $(pasted)"

# An image each way, too large for one message: the client copies one, then the desktop another.
noise() { ffmpeg -v error -y -f rawvideo -pix_fmt rgb24 -s $1 -i /dev/urandom -frames:v 1 $2; }
noise 400x300 /tmp/to-host.png; noise 300x300 /tmp/on-desktop.png
(sleep 3; echo "pasted image on the desktop after the client copied: $(paste image/png | sha256sum | cut -c1-12)"
 copy image/png </tmp/on-desktop.png) &
IMAGE=/tmp/to-host.png python3 wsclient.py '{"password":""}' 6 /tmp/out.flv | grep "clipboard image"; wait $!
echo "images expected: to the host $(sha256sum </tmp/to-host.png | cut -c1-12), from it $(sha256sum </tmp/on-desktop.png | cut -c1-12)"

# Files each way: the client uploads two, which land in Downloads and on the clipboard; then files copied on
# the desktop are offered, and the client downloads them.
mkdir -p /tmp/up /tmp/offer; printf "a small note" >/tmp/up/note.txt; head -c 1000000 /dev/urandom >/tmp/up/data.bin
head -c 300000 /dev/urandom >/tmp/offer/offered.bin
(sleep 4; echo "pasted files on the desktop after the upload: $(paste text/uri-list | tr "\r\n" "  ")"
 echo "saved: $(cd ~/Downloads && sha256sum * | cut -c1-12,65- | tr "\n" " ")"
 printf "file:///tmp/offer/offered.bin\r\n" | copy text/uri-list) &
UPLOAD=/tmp/up/note.txt:/tmp/up/data.bin python3 wsclient.py '{"password":""}' 8 /tmp/f.flv | grep "uploaded\|saved\|offered\|downloaded\|file-failed"; wait $!
echo "files expected: $(sha256sum /tmp/up/* /tmp/offer/* | cut -c1-12,65- | tr "\n" " ")"
sort /tmp/host.log | uniq -c | cut -c1-170
[ $1 = mutter ] && grep -i "remote\|clipboard\|selection" /tmp/compositor.log | tail -3 | cut -c1-160
