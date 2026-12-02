# Sourced by the tests that run in a container: starts a headless desktop and the host on it.

# Headless sway, each argument a line of its config; without arguments, with sway's own config.
sway_up() {
  if [ $# -gt 0 ]; then printf '%s\n' "$@" >/tmp/sway.conf; set -- -c /tmp/sway.conf; fi
  WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 sway "$@" >/tmp/sway.log 2>&1 &
  sleep 3
  export WAYLAND_DISPLAY=wayland-1 SWAYSOCK=$(ls $XDG_RUNTIME_DIR/sway-ipc.*.sock)
}

# GNOME's (mutter) or KDE's (kwin) compositor, headless; then its own options for the screens, by default one
# of 1920x1080. It needs the session of session_up.
wayland_up() {
  compositor=$1; shift
  if [ $compositor = kwin ]; then
    kwin_wayland --virtual --width 1920 --height 1080 "$@" --no-lockscreen --socket wayland-0 >/tmp/compositor.log 2>&1 &
  else
    [ $# -gt 0 ] || set -- --virtual-monitor 1920x1080
    mutter --headless --wayland "$@" >/tmp/compositor.log 2>&1 &
  fi
  sleep 5
  export WAYLAND_DISPLAY=wayland-0
}

# A terminal on the Wayland desktop that is up, running the given shell command.
terminal() {
  foot -F sh -c "$1" >/tmp/foot.log 2>&1 &
  sleep 2
}

# An X server on display :1 with one screen of the given size, by default 1920x1080.
xvfb_up() {
  Xvfb :1 -screen 0 ${1:-1920x1080}x24 >/tmp/x.log 2>&1 &
  sleep 2
}

# A system bus and a D-Bus session with PipeWire in it: runs the calling script again inside the session, with
# the arguments given (its own), and returns there.
session_up() {
  if [ -z "$IN_SESSION" ]; then
    dbus-uuidgen --ensure; mkdir -p /run/dbus; dbus-daemon --system --fork 2>/dev/null
    exec dbus-run-session -- env IN_SESSION=1 sh "$0" "$@"
  fi
  pipewire >/tmp/pipewire.log 2>&1 & sleep 1; wireplumber >/tmp/wireplumber.log 2>&1 &
  sleep 2
}

# PulseAudio's interface to that PipeWire, with a sink that plays nowhere as the default one: what is played
# goes there, and the host records it.
sound_up() {
  pipewire-pulse >/tmp/pulse.log 2>&1 & sleep 1
  pactl load-module module-null-sink sink_name=test >/dev/null; pactl set-default-sink test
}

# No password, and a certificate for localhost and 127.0.0.1 made as standins/tailscale makes Tailscale's: the
# host makes none itself.
host_ready() {
  ./remote-desktop password --none >/dev/null
  standins/tailscale cert --cert-file ~/.config/remote-desktop/certificate.pem \
    --key-file ~/.config/remote-desktop/key.pem localhost
}

# The host without a password on 127.0.0.1:8765, logging to /tmp/host.log, and how it exited.
host_up() {
  host_ready
  (./remote-desktop serve 127.0.0.1:8765 >>/tmp/host.log 2>&1; echo "host exited with status $?" >>/tmp/host.log) &
  sleep 2
}
