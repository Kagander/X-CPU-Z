"""Pack a set of square PNGs into a Windows .ico file.

Explorer draws a program's icon from the RT_GROUP_ICON resource inside the
.exe, not from anything the program does at runtime, so the Windows build
needs the icon as an .ico to embed at link time.

Sizes up to 128 are written as 32-bit BMPs, the form every Windows shell
back to XP understands. The 256 entry is stored as the PNG itself, which is
how the format carries that size - a 256x256 BMP entry cannot record its own
width, since the directory field holding it is one byte.
"""

import struct
import sys

from png_to_rgba import decode

PNG_ENTRY_FROM = 256


def bmp_entry(width, height, rgba):
    """A 32-bit bottom-up DIB plus the 1-bit AND mask the format still wants."""
    xor = bytearray()
    for row in range(height - 1, -1, -1):
        line = rgba[row * width * 4 : (row + 1) * width * 4]
        for i in range(0, len(line), 4):
            r, g, b, a = line[i : i + 4]
            xor += bytes((b, g, r, a))

    # One bit per pixel, rows padded to four bytes. Modern Windows composites
    # with the alpha channel and ignores this, but a wrong mask shows up as a
    # black box in the places that still read it.
    mask_stride = ((width + 31) // 32) * 4
    mask = bytearray()
    for row in range(height - 1, -1, -1):
        bits = bytearray(mask_stride)
        for col in range(width):
            if rgba[(row * width + col) * 4 + 3] == 0:
                bits[col // 8] |= 0x80 >> (col % 8)
        mask += bits

    header = struct.pack(
        "<IiiHHIIiiII",
        40,            # biSize
        width,
        height * 2,    # biHeight covers the XOR and AND halves together
        1,             # biPlanes
        32,            # biBitCount
        0,             # biCompression: BI_RGB
        len(xor) + len(mask),
        0, 0, 0, 0,
    )
    return header + bytes(xor) + bytes(mask)


def main():
    out, srcs = sys.argv[1], sys.argv[2:]
    if not srcs:
        raise SystemExit("usage: png_to_ico.py OUT.ico IN.png [IN.png ...]")

    images = []
    for src in srcs:
        width, height, rgba = decode(src)
        if width != height:
            raise SystemExit("%s is %dx%d; icon images must be square" % (src, width, height))
        if width > 256:
            raise SystemExit("%s is %dpx; .ico cannot hold anything above 256" % (src, width))
        if width >= PNG_ENTRY_FROM:
            images.append((width, open(src, "rb").read()))
        else:
            images.append((width, bmp_entry(width, height, rgba)))

    images.sort(key=lambda i: i[0])
    offset = 6 + 16 * len(images)
    directory = bytearray()
    for width, payload in images:
        directory += struct.pack(
            "<BBBBHHII",
            width % 256,   # 256 is recorded as 0; the field is one byte
            width % 256,
            0,             # palette size: none, this is a true-colour image
            0,
            1,             # colour planes
            32,
            len(payload),
            offset,
        )
        offset += len(payload)

    body = b"".join(payload for _, payload in images)
    with open(out, "wb") as f:
        f.write(struct.pack("<HHH", 0, 1, len(images)) + bytes(directory) + body)

    print("%s: %s (%d bytes)" % (out, ", ".join(str(w) for w, _ in images), 6 + len(directory) + len(body)))


if __name__ == "__main__":
    main()
