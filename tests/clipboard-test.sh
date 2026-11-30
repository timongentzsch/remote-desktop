#!/bin/sh
# Checks clipboard sharing in both directions on a headless compositor. Argument: sway or kwin.
export KIND=$1
exec dbus-run-session -- sh -c '
  pipewire >/tmp/pipewire.log 2>&1 & sleep 1; wireplumber >/tmp/wireplumber.log 2>&1 &
  sleep 2
  if [ "$KIND" = kwin ]; then
    kwin_wayland --virtual --width 1920 --height 1080 --no-lockscreen --socket wayland-0 >/tmp/compositor.log 2>&1 &
    export WAYLAND_DISPLAY=wayland-0
  else
    WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 sway >/tmp/compositor.log 2>&1 &
    export WAYLAND_DISPLAY=wayland-1
  fi
  sleep 5
  ./remote-desktop password --none >/dev/null
  ./remote-desktop serve 127.0.0.1:8765 >/tmp/host.log 2>&1 &
  sleep 2
  (sleep 3; printf "copied on the desktop: äöü" | wl-copy) &
  python3 wsclient.py "{\"password\":\"\"}" 6 /tmp/out.flv "[\"clipboard\", \"from the client: grüße 123\", 0]" | grep "clipboard\|first video"
  echo "desktop clipboard after the client copied (read before the desktop copy): see below"
  python3 wsclient.py "{\"password\":\"\"}" 2 /tmp/out.flv "[\"clipboard\", \"second text from the client\", 0]" | grep "clipboard"
  echo "desktop clipboard now: $(wl-paste -n 2>/dev/null | head -c 100)"
  # An image each way, too large for one message: the client copies one, then the desktop another.
  python3 noise-png.py 400 300 /tmp/to-host.png; python3 noise-png.py 300 300 /tmp/on-desktop.png
  (sleep 3; echo "pasted image on the desktop after the client copied: $(wl-paste --type image/png | sha256sum | cut -c1-12)"
   wl-copy --type image/png </tmp/on-desktop.png) &
  IMAGE=/tmp/to-host.png python3 wsclient.py "{\"password\":\"\"}" 6 /tmp/out.flv | grep "clipboard image"; wait $!
  echo "images expected: to the host $(sha256sum </tmp/to-host.png | cut -c1-12), from it $(sha256sum </tmp/on-desktop.png | cut -c1-12)"
  # Files each way: the client uploads two, which land in Downloads and on the clipboard; then files copied on
  # the desktop are offered, and the client downloads them.
  mkdir -p /tmp/up /tmp/offer; printf "a small note" >/tmp/up/note.txt; head -c 1000000 /dev/urandom >/tmp/up/data.bin
  head -c 300000 /dev/urandom >/tmp/offer/offered.bin
  (sleep 4; echo "pasted files on the desktop after the upload: $(wl-paste --type text/uri-list | tr "\r\n" "  ")"; echo "saved: $(cd ~/Downloads && sha256sum * | cut -c1-12,65- | tr "\n" " ")"
   printf "file:///tmp/offer/offered.bin\r\n" | wl-copy --type text/uri-list) &
  UPLOAD=/tmp/up/note.txt:/tmp/up/data.bin python3 wsclient.py "{\"password\":\"\"}" 8 /tmp/f.flv | grep "uploaded\|saved\|offered\|downloaded\|file-failed"; wait $!
  echo "files expected: $(sha256sum /tmp/up/* /tmp/offer/* | cut -c1-12,65- | tr "\n" " ")"
  cat /tmp/host.log | cut -c1-160
'
