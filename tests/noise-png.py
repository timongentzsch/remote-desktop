"""Writes a PNG of random pixels, which do not compress: noise-png.py WIDTH HEIGHT OUT."""
import os, struct, sys, zlib

width, height, out = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
chunk = lambda kind, data: struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
rows = b"".join(b"\0" + os.urandom(width * 3) for _ in range(height))
header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)  # 8-bit RGB
open(out, "wb").write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))
