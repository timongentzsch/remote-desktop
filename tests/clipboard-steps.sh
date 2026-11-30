# The image and file steps of the clipboard tests, sourced by each after its text steps. The desktop's clipboard
# is reached through `copy_as TYPE`, which copies its input, and `paste_as TYPE`, which writes what is pasted.
# An image each way, too large for one message: the client copies one, then the desktop another.
python3 noise-png.py 400 300 /tmp/to-host.png; python3 noise-png.py 300 300 /tmp/on-desktop.png
(sleep 3; echo "pasted image on the desktop after the client copied: $(paste_as image/png | sha256sum | cut -c1-12)"
 copy_as image/png </tmp/on-desktop.png) &
IMAGE=/tmp/to-host.png python3 wsclient.py '{"password":""}' 6 /tmp/out.flv | grep "clipboard image"; wait $!
echo "images expected: to the host $(sha256sum </tmp/to-host.png | cut -c1-12), from it $(sha256sum </tmp/on-desktop.png | cut -c1-12)"
# Files each way: the client uploads two, which land in Downloads and on the clipboard; then files copied on
# the desktop are offered, and the client downloads them.
mkdir -p /tmp/up /tmp/offer; printf "a small note" >/tmp/up/note.txt; head -c 1000000 /dev/urandom >/tmp/up/data.bin
head -c 300000 /dev/urandom >/tmp/offer/offered.bin
(sleep 4; echo "pasted files on the desktop after the upload: $(paste_as text/uri-list | tr "\r\n" "  ")"
 echo "saved: $(cd ~/Downloads && sha256sum * | cut -c1-12,65- | tr "\n" " ")"
 printf "file:///tmp/offer/offered.bin\r\n" | copy_as text/uri-list) &
UPLOAD=/tmp/up/note.txt:/tmp/up/data.bin python3 wsclient.py '{"password":""}' 8 /tmp/f.flv | grep "uploaded\|saved\|offered\|downloaded\|file-failed"; wait $!
echo "files expected: $(sha256sum /tmp/up/* /tmp/offer/* | cut -c1-12,65- | tr "\n" " ")"
