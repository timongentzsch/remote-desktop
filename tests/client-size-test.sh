#!/bin/sh
# Wayland: a client that asks for a screen of its window's size gets a screen of its own at that size while the
# machine's own are switched off, resized when its window is, and the machine's screens back once it has gone,
# also from a host that was killed meanwhile. Argument: sway, kwin or mutter.
case $1 in
sway)
  printf 'output HEADLESS-1 resolution 1920x1080 position 0 0\nexec foot -F sh -c "ls -la /usr/bin; sleep 1000"\n' > /tmp/sway.conf
  WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 sway -c /tmp/sway.conf >/tmp/sway.log 2>&1 &
  sleep 3
  export WAYLAND_DISPLAY=wayland-1 SWAYSOCK=$(ls $XDG_RUNTIME_DIR/sway-ipc.*.sock)
  state() {
    swaymsg -r -t get_outputs | python3 -c "import json, sys
print(', '.join(f\"{o['name']} {o['rect']['width']}x{o['rect']['height']}\" for o in json.load(sys.stdin) if o['active']))"
  } ;;
kwin|mutter)
  if [ -z "$IN_SESSION" ]; then
    dbus-uuidgen --ensure; mkdir -p /run/dbus; dbus-daemon --system --fork 2>/dev/null
    exec dbus-run-session -- env IN_SESSION=1 sh "$0" "$@"
  fi
  pipewire >/tmp/pipewire.log 2>&1 & sleep 1; wireplumber >/tmp/wireplumber.log 2>&1 &
  sleep 2
  if [ $1 = kwin ]; then
    kwin_wayland --virtual --width 1920 --height 1080 --output-count 1 --no-lockscreen --socket wayland-0 >/tmp/compositor.log 2>&1 &
  else
    mutter --headless --wayland --virtual-monitor 1920x1080 >/tmp/compositor.log 2>&1 &
  fi
  sleep 5
  export WAYLAND_DISPLAY=wayland-0
  foot -F sh -c "ls -la /usr/bin; sleep 1000" >/tmp/foot.log 2>&1 &
  sleep 2
  if [ $1 = mutter ]; then
    state() {
      busctl --user --json=short call org.gnome.Mutter.DisplayConfig /org/gnome/Mutter/DisplayConfig \
        org.gnome.Mutter.DisplayConfig GetCurrentState | python3 -c "import json, sys
_, monitors, areas, _ = json.load(sys.stdin)['data']
size = {m[0][0]: f\"{mode[1]}x{mode[2]}\" for m in monitors for mode in m[1] if mode[6].get('is-current', {}).get('data')}
print(', '.join(f\"{spec[0]} {size[spec[0]]} at {area[2]}\" for area in areas for spec in area[5]))"
    }
  else
    state() {
      kscreen-doctor -j 2>/dev/null | python3 -c "import json, sys
print(', '.join(f\"{o['name']} {o['size']['width']}x{o['size']['height']} at {o['scale']}\" for o in json.load(sys.stdin)['outputs'] if o.get('enabled') is not False))"
    }
  fi ;;
esac
host() { ./remote-desktop serve 127.0.0.1:8765 >>/tmp/host.log 2>&1 & echo $! > /tmp/host.pid; sleep 2; }
./remote-desktop password --none >/dev/null
echo "before: $(state)"
host
login='{"password":"","size":"client","window":[1200,800,2],"bitrate":8000}'
(sleep 3; echo "during, window 1200x800 at two pixels each: $(state)") &
python3 wsclient.py "$login" 5 /tmp/c.flv >/dev/null; wait $!
sleep 1
echo "after: $(state)"
(sleep 4; echo "during, the window made 1000x700 a second in: $(state)") &
python3 wsclient.py "$login" 6 /tmp/r.flv '["window",[1000,700,2]]' >/dev/null; wait $!
sleep 1
echo "after: $(state)"
echo "picture sizes: $(ffprobe -v error -select_streams v -show_entries frame=width,height -of csv=p=0 /tmp/r.flv | uniq | tr '\n' ' ')"
(sleep 2; echo "during, then the host is killed: $(state)"; kill -9 $(cat /tmp/host.pid)) &
python3 wsclient.py "$login" 4 /tmp/d.flv >/dev/null 2>&1; wait $!
echo "with the killed host's screen left: $(state)"
host
echo "after the host started again: $(state)"
grep -v "^$" /tmp/host.log | sort | uniq -c | cut -c1-170
