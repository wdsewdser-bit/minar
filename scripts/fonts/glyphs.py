"""Writes crates/server/src/text_picture/glyphs.bin: the characters that Minar can draw, from two fonts under the OFL.

Usage: python scripts/fonts/glyphs.py CascadiaMono.ttf NotoSansSC-VF.ttf
Needs Pillow and fontTools. A record is the code point (u32, little endian; bit 31: bold, bit 30: 16 pixels wide, not 8)
and 14 rows of pixels with 2 bits each. The file is one zlib stream of records.
"""

import struct
import sys
import zlib
from pathlib import Path

from fontTools.ttLib import TTFont
from PIL import Image, ImageDraw, ImageFont

HEIGHT = 14


def font(path, size, weight):
    face = ImageFont.truetype(path, size)
    face.set_variation_by_axes([weight])
    return face


def main():
    mono_path, han_path = sys.argv[1:3]
    mono, bold, han = font(mono_path, 13, 400), font(mono_path, 13, 700), font(han_path, 14, 450)
    in_mono = set(TTFont(mono_path).getBestCmap())
    in_han = set(TTFont(han_path).getBestCmap())

    def bitmap(char, use_bold):
        if ord(char) in in_mono and mono.getlength(char) <= 9:
            face, width, left, base = bold if use_bold else mono, 8, 0, 11
        elif ord(char) in in_han and han.getlength(char) >= 12:
            face, width, left, base = han, 16, (16 - han.getlength(char)) / 2, 11
        elif ord(char) in in_han and han.getlength(char) <= 9:
            face, width, left, base = han, 8, (8 - han.getlength(char)) / 2, 11
        else:
            return None
        image = Image.new("L", (width, HEIGHT), 0)
        ImageDraw.Draw(image).text((left, base), char, font=face, fill=255, anchor="ls")
        return width, [min(3, int(v / 255 * 3 + 0.5)) for v in image.tobytes()]

    wanted = [(c, False) for c in range(0x21, 0x2E80) if chr(c).isprintable()]
    wanted += [(c, False) for c in [*range(0x3000, 0x3100), *range(0xFF01, 0xFFE7)] if chr(c).isprintable()]
    for charset in ("gb2312", "big5"):
        for c in range(0x4E00, 0xA000):
            try:
                chr(c).encode(charset)
            except UnicodeEncodeError:
                continue
            wanted.append((c, False))
    wanted += [(ord(c), True) for c in "0123456789\u2039\u203a"]

    records = bytearray()
    count = 0
    for code, use_bold in sorted(set(wanted)):
        drawn = bitmap(chr(code), use_bold)
        if drawn is None:
            continue
        width, pixels = drawn
        records += struct.pack("<I", code | use_bold << 31 | (width == 16) << 30)
        for i in range(0, len(pixels), 4):
            a, b, c, d = pixels[i : i + 4]
            records.append(a << 6 | b << 4 | c << 2 | d)
        count += 1
    target = Path(__file__).parents[2] / "crates/server/src/text_picture/glyphs.bin"
    target.write_bytes(zlib.compress(bytes(records), 9))
    print(count, "characters,", target.stat().st_size, "bytes")


main()
