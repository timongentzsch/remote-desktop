"""Rebuilds the 4:4:4 picture from one decoded frame that carries full colour detail stacked in 4:2:0 at twice
the height (native/src/stream/convert.rs): unstack.py WIDTH HEIGHT IN.yuv OUT.yuv, IN raw yuv420p of WIDTH x
2*HEIGHT (of which it may hold several frames: the last is taken), OUT raw yuv444p of WIDTH x HEIGHT, both in
full range as the stream is."""
import sys

width, height, source, target = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
luma_size = width * 2 * height
raw = open(source, "rb").read()[-luma_size * 3 // 2:]
y, u, v = raw[:luma_size], raw[luma_size:luma_size + luma_size // 4], raw[luma_size + luma_size // 4:]
half_width, half_height = width // 2, height // 2
full_u, full_v = bytearray(width * height), bytearray(width * height)
for row in range(height):
    at = row // 2
    for column in range(width):
        x = column // 2
        if column % 2 == row % 2:
            chroma_row = at + (column % 2) * half_height
            got_u, got_v = u[chroma_row * half_width + x], v[chroma_row * half_width + x]
        else:
            tile_column = x + (row % 2) * half_width
            got_u = y[(height + at) * width + tile_column]
            got_v = y[(height + half_height + at) * width + tile_column]
        full_u[row * width + column], full_v[row * width + column] = got_u, got_v
open(target, "wb").write(y[:width * height] + bytes(full_u) + bytes(full_v))
