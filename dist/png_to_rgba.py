"""Decode a non-interlaced 8-bit PNG to a raw RGBA blob.

The GUI needs its window icon as plain RGBA bytes, and pulling in an image
decoder as a dependency to read one 64x64 file the build already produced
would be a poor trade. This handles exactly the subset Chrome emits - 8-bit
colour type 2 or 6, no interlacing - and refuses anything else rather than
guessing.
"""

import struct
import sys
import zlib

CHANNELS = {2: 3, 6: 4}


def unfilter(raw, width, height, channels):
    stride = width * channels
    out = bytearray(stride * height)
    prev = bytearray(stride)
    pos = 0
    for row in range(height):
        ftype = raw[pos]
        pos += 1
        line = bytearray(raw[pos : pos + stride])
        pos += stride
        if ftype == 1:
            for i in range(channels, stride):
                line[i] = (line[i] + line[i - channels]) & 0xFF
        elif ftype == 2:
            for i in range(stride):
                line[i] = (line[i] + prev[i]) & 0xFF
        elif ftype == 3:
            for i in range(stride):
                left = line[i - channels] if i >= channels else 0
                line[i] = (line[i] + ((left + prev[i]) >> 1)) & 0xFF
        elif ftype == 4:
            for i in range(stride):
                a = line[i - channels] if i >= channels else 0
                b = prev[i]
                c = prev[i - channels] if i >= channels else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                line[i] = (line[i] + pr) & 0xFF
        elif ftype != 0:
            raise SystemExit("unsupported PNG filter type %d" % ftype)
        out[row * stride : (row + 1) * stride] = line
        prev = line
    return out


def decode(path):
    """Return (width, height, rgba_bytes) for a PNG this module supports."""
    data = open(path, "rb").read()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise SystemExit("%s is not a PNG" % path)

    idat = bytearray()
    width = height = depth = ctype = interlace = None
    pos = 8
    while pos < len(data):
        (length,) = struct.unpack(">I", data[pos : pos + 4])
        kind = data[pos + 4 : pos + 8]
        body = data[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if kind == b"IHDR":
            width, height, depth, ctype, _, _, interlace = struct.unpack(">IIBBBBB", body)
        elif kind == b"IDAT":
            idat += body
        elif kind == b"IEND":
            break

    if depth != 8 or ctype not in CHANNELS or interlace != 0:
        raise SystemExit(
            "only 8-bit non-interlaced RGB/RGBA PNGs are supported "
            "(got depth %s, colour type %s, interlace %s)" % (depth, ctype, interlace)
        )

    channels = CHANNELS[ctype]
    pixels = unfilter(zlib.decompress(bytes(idat)), width, height, channels)

    if channels == 3:
        rgba = bytearray()
        for i in range(0, len(pixels), 3):
            rgba += pixels[i : i + 3] + b"\xff"
        pixels = rgba

    return width, height, bytes(pixels)


def main():
    src, dst = sys.argv[1], sys.argv[2]
    width, height, pixels = decode(src)
    open(dst, "wb").write(pixels)
    print("%s: %dx%d -> %s (%d bytes)" % (src, width, height, dst, len(pixels)))


if __name__ == "__main__":
    main()
