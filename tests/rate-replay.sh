#!/bin/sh
# Use this same driver for every revision, even when the older one lacks the test.
set -eu
tests=$(dirname "$0")
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cp "$tests/rate-replay.rs" "$dir/"
cp "${1:-$tests/../native/src/rate.rs}" "$dir/rate.rs"
rustc --edition=2024 -O "$dir/rate-replay.rs" -o "$dir/replay"
"$dir/replay" >"$dir/first"
"$dir/replay" >"$dir/second"
cmp "$dir/first" "$dir/second"
cat "$dir/first"
