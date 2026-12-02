# Builds the host for Windows and runs its tests under Wine: Rust's x86_64-pc-windows-gnu target, mingw-w64 with
# POSIX threads (which nvenc.c uses), nasm for x264, and Wine 10, which Debian 13 has (Debian 12's Wine 8 cannot
# run current Rust binaries).
FROM rust:1-trixie
RUN apt-get update && apt-get install -y --no-install-recommends nasm gcc-mingw-w64-x86-64-posix wine wine64 \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-pc-windows-gnu && rustup component add clippy
