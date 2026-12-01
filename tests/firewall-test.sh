#!/bin/sh
# install and uninstall with a real ufw and a real firewalld, which takes --cap-add NET_ADMIN: the rule opens the
# host's port for the tailnet, follows a change of port, takes the place of an earlier version's rule for
# everyone, and goes with uninstall. sudo, modprobe and udevadm are stand-ins as in install-test.sh, and tailscale
# is tailscale-standin.
mkdir -p /fake /etc/udev/rules.d /run/dbus
printf '#!/bin/sh\nexec "$@"\n' > /fake/sudo
for tool in modprobe udevadm; do printf '#!/bin/sh\n' > /fake/$tool; done
cp ./tailscale-standin /fake/tailscale
chmod +x /fake/*; export PATH=/fake:$PATH USER=${USER:-root}
cp ./remote-desktop /tmp/remote-desktop
install() { /tmp/remote-desktop install --no-password "$@" >/dev/null || exit 1; }
expect() { [ "$2" = "$3" ] && echo "$1: $2" || { echo "FAILED, $1: '$2' instead of '$3'"; exit 1; }; }

# ufw answers in the system's language where it has the words for it. Here it is given German ones for its
# status line, and the system is German from here on.
python3 - <<'PY'
import os, struct
words = {"": "Content-Type: text/plain; charset=UTF-8\n", "Status: active%s": "Status: Aktiv%s"}
keys, values = [key.encode() for key in sorted(words)], [words[key].encode() for key in sorted(words)]
table, at, entries = 28 + 16 * len(keys), 28 + 16 * len(keys), []
for text in keys + values:
    entries.append(struct.pack("<II", len(text), at)); at += len(text) + 1
os.makedirs("/usr/share/locale/de/LC_MESSAGES", exist_ok=True)
with open("/usr/share/locale/de/LC_MESSAGES/ufw.mo", "wb") as catalogue:
    catalogue.write(struct.pack("<IIIIIII", 0x950412DE, 0, len(keys), 28, 28 + 8 * len(keys), 0, table))
    catalogue.write(b"".join(entries) + b"".join(text + b"\0" for text in keys + values))
PY
export LANGUAGE=de
sed -i 's/^IPV6=.*/IPV6=no/' /etc/default/ufw
ufw --force enable >/dev/null || exit 1
rules() { ufw show added | sed 1d | tr '\n' ';'; }
expect "ufw says its status in German" "$(ufw status | head -1)" "Status: Aktiv"
ports() { iptables -S ufw-user-input | grep -o "dport [0-9]*" | sort -u | tr '\n' ';'; }
install
expect "ufw, for the tailnet" "$(rules) $(ports)" "ufw allow in on tailscale0 to any app remote-desktop; dport 443;"
ufw allow remote-desktop >/dev/null; install # what an earlier version made without Tailscale
expect "ufw, instead of for everyone" "$(rules) $(ports)" "ufw allow in on tailscale0 to any app remote-desktop; dport 443;"
install --port=8765
expect "ufw, on port 8765" "$(rules) $(ports)" "ufw allow in on tailscale0 to any app remote-desktop; dport 8765;"
/tmp/remote-desktop uninstall >/dev/null
expect "ufw, uninstalled" "$(rules) $(ls /etc/ufw/applications.d/remote-desktop 2>/dev/null)" "(None); "
ufw disable >/dev/null

dbus-daemon --system --fork
firewalld --nofork --nopid >/tmp/firewalld.log 2>&1 &
for try in $(seq 40); do firewall-cmd --state 2>/dev/null | grep -q running && break; sleep 0.5; done
firewall-cmd -q --permanent --zone=trusted --add-interface=tailscale0
firewall-cmd -q --reload
zone() { echo "$(firewall-cmd --zone=$1 --list-services | tr ' ' '\n' | grep remote-desktop) ports: $(firewall-cmd --zone=$1 --list-ports)"; }
service() { firewall-cmd --permanent --service=remote-desktop --get-ports 2>/dev/null; }
install --port=443
expect "firewalld, for the tailnet" "$(zone public) / $(zone trusted) / $(service)" " ports:  / remote-desktop ports:  / 443/tcp 443/udp"
firewall-cmd -q --permanent --zone=public --add-service=remote-desktop; firewall-cmd -q --reload; install
expect "firewalld, instead of for everyone" "$(zone public) / $(zone trusted)" " ports:  / remote-desktop ports: "
install --port=8765
expect "firewalld, on port 8765" "$(zone public) / $(zone trusted) / $(service)" " ports:  / remote-desktop ports:  / 8765/tcp 8765/udp"
# Tailscale's interface in no zone of its own, as firewalld has it unless someone put it in one.
firewall-cmd -q --permanent --zone=trusted --remove-interface=tailscale0; firewall-cmd -q --reload
rich() { firewall-cmd --zone=public --list-rich-rules | grep -c "source address=.* service name=\"remote-desktop\" accept"; }
install
expect "firewalld, for the tailnet by its addresses" "$(zone public) / $(rich) rules" " ports:  / 2 rules"
/tmp/remote-desktop uninstall >/dev/null
expect "firewalld, uninstalled" "$(zone public) / $(service) $(ls /etc/firewalld/services/remote-desktop.xml 2>/dev/null)" " ports:  /  "
