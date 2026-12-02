#!/bin/sh
# The window with several machines, through the real client against one host (see window-check.mjs): prints
# each of its steps, ok or FAIL.
cd "$(dirname "$0")"
. ./network.sh
serve "video full"
listening
browser
docker exec rd-rate-client node window-check.mjs https://rd-rate-host:8765/ 60 2>&1 | grep "^ok\|^FAIL"
clean
