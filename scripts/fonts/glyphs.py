"""Writes crates/server/src/text_picture/glyphs.bin: the characters that Minar can draw, from three fonts under the OFL.

Usage: python scripts/fonts/glyphs.py CascadiaMono.ttf NotoSansSC-VF.ttf LiberationMono-Regular.ttf
Needs Pillow and fontTools. A record is the code point (u32, little endian; bit 31: bold, bit 30: 16 pixels wide,
bit 29: 6 pixels wide, bit 28: 7 pixels wide, not 8) and 14 rows of pixels with 2 bits each, filled up to a whole byte. The file is one zlib stream of
records.
"""

import struct
import sys
import zlib
from pathlib import Path

from fontTools.ttLib import TTFont
from PIL import Image, ImageDraw, ImageFont

HEIGHT = 14
# The ASCII characters that are easy to take for another one. They have no narrow glyph.
ALIKE = set("Il1jJOo0QqS5B8Z2G6g9-/\\.[]{}()\"';:|,<>%$#@=+*`!?")


def font(path, size, weight):
    face = ImageFont.truetype(path, size)
    face.set_variation_by_axes([weight])
    return face


def pack(pixels):
    pixels = [*pixels, *[0] * (-len(pixels) % 4)]
    return bytes(a << 6 | b << 4 | c << 2 | d for a, b, c, d in zip(*[iter(pixels)] * 4))


def narrow(face, char, width):
    """An ASCII character at 13 pixels, pressed to a width. Cascadia Mono gets hard to read when it is narrow."""
    image = Image.new("L", (22, 22))
    ImageDraw.Draw(image).text((2, 14), char, font=face, anchor="ls", fill=255)
    left, top, right, bottom = image.getbbox()
    cell = (min(2, left), min(3, top), max(2 + round(face.getlength("0")), right), max(17, bottom))
    image = image.crop(cell).resize((width, HEIGHT), Image.Resampling.LANCZOS)
    return [round(v * 3 / 255) for v in image.tobytes()]


def main():
    mono_path, han_path, narrow_path = sys.argv[1:4]
    mono, bold, han = font(mono_path, 13, 400), font(mono_path, 13, 700), font(han_path, 14, 450)
    in_mono = set(TTFont(mono_path).getBestCmap())
    in_han = set(TTFont(han_path).getBestCmap())

    def bitmap(char, use_bold):
        if char == "\u2212":
            # Twice as long as a hyphen.
            return 16, [3 if 6 <= y < 8 and 2 <= x < 14 else 0 for y in range(HEIGHT) for x in range(16)]
        if ord(char) in in_mono and mono.getlength(char) <= 9:
            face, width, left, base = bold if use_bold else mono, 8, 0, 11
        elif ord(char) in in_han and han.getlength(char) >= 12:
            # One pixel lower than the letters, or most Han characters lose the top of a stroke. The full-width marks stay
            # above their underline.
            base = 11 if 0xFF01 <= ord(char) <= 0xFF5E else 12
            face, width, left = han, 16, (16 - han.getlength(char)) / 2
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
        records += pack(pixels)
        count += 1
    narrow_face = ImageFont.truetype(narrow_path, 13)
    for flag, width in ((1 << 29, 6), (1 << 28, 7)):
        for code in range(0x21, 0x7F):
            if chr(code) not in ALIKE:
                records += struct.pack("<I", code | flag) + pack(narrow(narrow_face, chr(code), width))
                count += 1
    target = Path(__file__).parents[2] / "crates/server/src/text_picture/glyphs.bin"
    target.write_bytes(zlib.compress(bytes(records), 9))
    print(count, "characters,", target.stat().st_size, "bytes")


main()
