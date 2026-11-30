#!/bin/sh
# GNOME (headless Mutter): clipboard sharing in both directions.
exec dbus-run-session -- sh -c '
  pipewire >/tmp/pipewire.log 2>&1 & sleep 1; wireplumber >/tmp/wireplumber.log 2>&1 &
  sleep 2
  mutter --headless --wayland --virtual-monitor 1920x1080 >/tmp/compositor.log 2>&1 &
  sleep 5
  export WAYLAND_DISPLAY=wayland-0
  foot -F sh -c "while :; do date; sleep 0.5; done" >/tmp/foot.log 2>&1 &
  sleep 1
  ./remote-desktop password --none >/dev/null
  (./remote-desktop serve 127.0.0.1:8765 >/tmp/host.log 2>&1; echo "host exited with status $?" >>/tmp/host.log) &
  sleep 2
  # Applications reach the clipboard here through the X server Mutter runs: its Wayland seat has no keyboard,
  # which Wayland clipboard tools need.
  export DISPLAY=:0 XAUTHORITY=$(ls $XDG_RUNTIME_DIR/.mutter-Xwaylandauth.* | head -1)
  paste() { timeout 3 xclip -selection clipboard -o 2>&1 | tr "\n" " "; }
  printf "on the desktop before anyone connected" | xclip -selection clipboard -i; sleep 0.5
  (sleep 2; echo "pasted on the desktop after the client copied: $(paste)"; sleep 1; printf "copied on the desktop: äöü" | xclip -selection clipboard -i) &
  python3 wsclient.py "{\"password\":\"\"}" 6 /tmp/a.flv "[\"clipboard\", \"from the client: grüße 123\", 0]" | grep "clipboard"; wait $!
  echo "pasted on the desktop after the session: $(paste)"
  # An image each way, too large for one message: the client copies one, then the desktop another.
  python3 noise-png.py 400 300 /tmp/to-host.png; python3 noise-png.py 300 300 /tmp/on-desktop.png
  (sleep 3; echo "pasted image on the desktop after the client copied: $(timeout 3 xclip -selection clipboard -o -t image/png | sha256sum | cut -c1-12)"
   xclip -selection clipboard -t image/png -i /tmp/on-desktop.png) &
  IMAGE=/tmp/to-host.png python3 wsclient.py "{\"password\":\"\"}" 6 /tmp/a.flv | grep "clipboard image"; wait $!
  echo "images expected: to the host $(sha256sum </tmp/to-host.png | cut -c1-12), from it $(sha256sum </tmp/on-desktop.png | cut -c1-12)"
  # Files each way: the client uploads two, which land in Downloads and on the clipboard; then files copied on
  # the desktop are offered, and the client downloads them.
  mkdir -p /tmp/up /tmp/offer; printf "a small note" >/tmp/up/note.txt; head -c 1000000 /dev/urandom >/tmp/up/data.bin
  head -c 300000 /dev/urandom >/tmp/offer/offered.bin
  (sleep 4; echo "pasted files on the desktop after the upload: $(timeout 3 xclip -selection clipboard -o -t text/uri-list | tr "\r\n" "  ")"; echo "saved: $(cd ~/Downloads && sha256sum * | cut -c1-12,65- | tr "\n" " ")"
   printf "file:///tmp/offer/offered.bin\r\n" | xclip -selection clipboard -t text/uri-list -i) &
  UPLOAD=/tmp/up/note.txt:/tmp/up/data.bin python3 wsclient.py "{\"password\":\"\"}" 8 /tmp/f.flv | grep "uploaded\|saved\|offered\|downloaded\|file-failed"; wait $!
  echo "files expected: $(sha256sum /tmp/up/* /tmp/offer/* | cut -c1-12,65- | tr "\n" " ")"
  sort /tmp/host.log | uniq -c | cut -c1-170
  grep -i "remote\|clipboard\|selection" /tmp/compositor.log | tail -3 | cut -c1-160
'
