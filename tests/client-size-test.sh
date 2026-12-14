#!/bin/sh
# Wayland: a client that asks for a screen of its window's size gets a screen of its own at that size while the
# machine's own are switched off, resized when its window is, and the machine's screens back once it has gone,
# also from a host that was killed meanwhile. Argument: sway, kwin or mutter.
. ./desktop.sh
case $1 in
sway)
  sway_up 'output HEADLESS-1 resolution 1920x1080 position 0 0' 'exec foot -F sh -c "ls -la /usr/bin; sleep 1000"'
  state() {
    swaymsg -r -t get_outputs | python3 -c "import json, sys
print(', '.join(f\"{o['name']} {o['rect']['width']}x{o['rect']['height']}\" for o in json.load(sys.stdin) if o['active']))"
  } ;;
kwin|mutter)
  session_up "$@"
  wayland_up $1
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
echo "before: $(state)"
host_up
login='{"password":"","size":"client","window":[1200,800,2],"bitrate":8000}'
(
  sleep 3
  active=$(state)
  echo "during, window 1200x800 at two pixels each: $active"
  if [ "$1" = mutter ]; then
    case "$active" in
      *" 2400x1600 at "*) ;;
      *) echo "wrong virtual screen size during GNOME capture" >&2; exit 1 ;;
    esac
  fi
) &
python3 wsclient.py "$login" 5 /tmp/c.flv >/dev/null; wait $! || exit 1
sleep 1
echo "after: $(state)"
(sleep 4; echo "during, the window made 1000x700 a second in: $(state)") &
python3 wsclient.py "$login" 6 /tmp/r.flv '["window",[1000,700,2]]' >/dev/null; wait $!
sleep 1
echo "after: $(state)"
echo "picture sizes: $(ffprobe -v error -select_streams v -show_entries frame=width,height -of csv=p=0 /tmp/r.flv | uniq | tr '\n' ' ')"
(sleep 2; echo "during, then the host is killed: $(state)"; kill -9 $(pidof remote-desktop)) &
python3 wsclient.py "$login" 4 /tmp/d.flv >/dev/null 2>&1; wait $!
echo "with the killed host's screen left: $(state)"
host_up
echo "after the host started again: $(state)"
grep -v "^$" /tmp/host.log | sort | uniq -c | cut -c1-170
