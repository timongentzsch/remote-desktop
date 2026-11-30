#!/bin/sh
# The whole regression: builds and checks the host, then runs it on every kind of desktop, each in a container.
# It prints every step's figures for reading; nothing but the checks at the start says pass or fail by itself.
# Needs Docker, the images (./images.sh) and /dev/uinput. Steps on the GPU's encoder run where Docker has an
# NVIDIA card to give.
cd "$(dirname "$0")"
docker info 2>/dev/null | grep -q "Runtimes:.*nvidia" && gpu="--gpus all -e NVIDIA_DRIVER_CAPABILITIES=all"
# The runtime folder is mounted afresh: the images as built on 2026-11-25 lack the one their Dockerfiles make.
run() { timeout 200 docker run --rm --cap-add SYS_NICE --device /dev/uinput --tmpfs /run/user/0:mode=0700 -v "$PWD":/test "$@" 2>&1; }
keep="frames (\|used\|encoding\|ended\|refused\|could not\|,yuv\|first video\|clipboard text\|clipboard image\|images expected\|uploaded\|downloaded\|offered\|saved:\|files expected\|sound packets\|after [0-9]* sessions\|host exited\|pasted\|sizes seen\|pointer\|shapes\|dB\|Hz\|left:\|right:"
screens="^screens\|picture\|asked\|no screen\|pointer\|first frame"
sized="before\|during\|after\|left\|picture"

echo "== checks"
docker run --rm $gpu -v "$PWD/..":/src -v rd-test-target:/src/native/target -v rd-test-cargo:/usr/local/cargo/registry \
  -w /src/native rd-test-build sh -ec '
    cargo fmt --check
    cargo clippy --release --all-targets -- --deny warnings
    cargo test --release --quiet
    cargo build --release --quiet
    install -o '"$(id -u) -g $(id -g)"' target/release/remote-desktop /src/tests/remote-desktop' || exit 1

echo "== sway: bursts";                 run rd-test-sway ./motion-test.sh sway 3000 10 "" 0.7 | grep "$keep"
echo "== sway: motion, sharp colour";   run rd-test-sway ./motion-test.sh sway 3000 8 '"chroma":"444",' | grep "$keep"
echo "== sway: sound";                  run rd-test-sway ./sound-test.sh | grep "$keep"
echo "== sway: clipboard";              run rd-test-sway ./clipboard-test.sh sway | grep "$keep"
echo "== sway: still picture";          run rd-test-sway ./quality-test.sh 3000 10 "" | grep "PSNR\|frames,"
echo "== sway: two screens";            run rd-test-sway ./screens-test.sh sway | grep "$screens"
echo "== sway: client size";            run rd-test-sway ./client-size-test.sh sway | grep "$sized"
echo "== sway: sessions in a row";      run rd-test-sway ./sessions-test.sh 20 "" 0.6 | grep "host exited\|encoding" | sort | uniq -c
echo "== sway: two viewers";            run rd-test-sway ./two-viewers.sh | grep "$keep"
echo "== sway: picture stops";          run rd-test-sway ./problems-test.sh
echo "== sway: no input device";        timeout 200 docker run --rm --cap-add SYS_NICE -v "$PWD":/test rd-test-sway ./problems-test.sh 2>&1
echo "== older sway: motion";           run rd-test-oldsway ./motion-test.sh sway 3000 8 "" | grep "$keep"
echo "== older sway: bursts";           run rd-test-oldsway ./motion-test.sh sway 3000 8 '"cursor":"yes",' 0.7 | grep "$keep"
echo "== older sway: clipboard";        run rd-test-oldsway ./clipboard-test.sh sway | grep "$keep"
echo "== older sway: two screens";      run rd-test-oldsway ./screens-test.sh sway | grep "$screens"
echo "== install without systemd";      run rd-test-oldsway ./install-test.sh || exit 1
echo "== the install script";           run --tmpfs /nx:noexec -v "$PWD/../install.sh":/install.sh rd-test-oldsway ./install-script-test.sh
echo "== install with ufw and firewalld"; run --cap-add NET_ADMIN rd-test-oldsway ./firewall-test.sh || exit 1
echo "== GNOME: motion";                run rd-test-gnome ./motion-test.sh mutter 8000 8 "" | grep "$keep"
echo "== GNOME: clipboard";             run rd-test-gnome ./clipboard-test.sh mutter | grep "$keep"
echo "== GNOME: two screens";           run rd-test-gnome ./screens-test.sh mutter | grep "$screens"
echo "== GNOME: client size";           run rd-test-gnome ./client-size-test.sh mutter | grep "$sized"
echo "== GNOME: pointer shapes";        run rd-test-gnome ./pointer-test.sh mutter | grep "pointer\|shapes"
echo "== KDE: motion";                  run --device /dev/dri rd-test-kde ./motion-test.sh kwin 8000 8 "" | grep "$keep"
echo "== KDE: clipboard";               run --device /dev/dri rd-test-kde ./clipboard-test.sh kwin | grep "$keep"
echo "== KDE: two screens";             run --device /dev/dri rd-test-kde ./screens-test.sh kwin | grep "$screens"
echo "== KDE: client size";             run --device /dev/dri rd-test-kde ./client-size-test.sh kwin | grep "$sized"
echo "== X11: motion";                  run rd-test-x11 ./motion-test.sh x11 8000 8 "" | grep "$keep"
echo "== X11: pointer, sessions";       run rd-test-x11 ./x11-extra.sh | grep "$keep"
echo "== X11: clipboard";               run rd-test-x11 ./clipboard-test.sh x11 | grep "$keep"
echo "== X11: resize";                  run rd-test-x11 ./x11-resize.sh | grep "$keep"
echo "== X11: client size";             run rd-test-x11 ./x11-client-size.sh xorg | grep "window\|during\|after\|picture\|screen is"
echo "== X11: client size, Xvfb";       run rd-test-x11 ./x11-client-size.sh xvfb | grep "window\|during\|after\|picture\|screen is"
echo "== X11: three monitors";          run rd-test-x11 ./screens-test.sh x11 | grep "$screens"
echo "== X11: pointer shapes";          run rd-test-x11 ./pointer-test.sh x11 | grep "pointer\|shapes"
# The clients so far speak TCP only. These watch through the real client in a browser, where video takes UDP.
echo "== browser: video over UDP, 2% of the packets lost";  ./loss-test.sh bbr 30 2 15
echo "== browser: UDP cut off and back";                    ./udp-test.sh 6 12 | awk 'NR % 3 == 0' | cut -c1-110
if [ -n "$gpu" ]; then
  echo "== GPU, sway: bursts";               run $gpu rd-test-sway ./motion-test.sh sway 3000 10 "" 0.7 | grep "$keep"
  echo "== GPU, sway: motion, sharp colour"; run $gpu rd-test-sway ./motion-test.sh sway 3000 8 '"chroma":"444",' | grep "$keep"
  echo "== GPU, sway: still picture";        run $gpu rd-test-sway ./quality-test.sh 3000 10 "" | grep "PSNR\|frames,"
  echo "== GPU, X11: motion";                run $gpu rd-test-x11 ./motion-test.sh x11 8000 8 "" | grep "$keep"
  echo "== GPU: 60 overlapping sessions";    run $gpu rd-test-sway ./sessions-test.sh 60 "" 0.6 | grep "host exited\|encoding" | sort | uniq -c
  echo "== GPU: two viewers";                run $gpu rd-test-sway ./two-viewers.sh | grep "$keep"
  echo "== GPU, browser: UDP cut off and back"; GPU="$gpu" ./udp-test.sh 6 12 | awk 'NR % 3 == 0 || /encoding/' | cut -c1-110
fi
echo "== done"
