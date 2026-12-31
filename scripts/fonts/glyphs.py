"""Writes crates/server/src/text_picture/glyphs.bin: the characters that Minar can draw, from four fonts under the OFL.

Usage: python scripts/fonts/glyphs.py CascadiaMono.ttf NotoSansSC-VF.ttf LiberationMono-Regular.ttf \
    NotoSans[wdth,wght].ttf
Needs Pillow and fontTools. A record is a head (u32, little endian) and 14 rows of pixels with 2 bits each, filled up to
a whole byte. The head has the code point in its low 21 bits, then 5 bits for the width in pixels, then the face. The
file is one zlib stream of records.
"""

import struct
import sys
import zlib
from pathlib import Path

from fontTools.ttLib import TTFont
from PIL import Image, ImageDraw, ImageFont

HEIGHT = 14
REGULAR, BOLD, NARROW, NARROWEST, PROPORTIONAL, CONDENSED = range(6)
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


def proportional(face, letter):
    """A letter that is as wide as its shape needs. The face is four times as large as the letter, and 12% too wide."""
    width = round(face.getlength(letter) * 0.88 / 4)
    image = Image.new("L", (120, 88))
    ImageDraw.Draw(image).text((8, 56), letter, font=face, anchor="ls", fill=255)
    box = (8, 12, 8 + width * 4 / 0.88, 12 + HEIGHT * 4)
    image = image.resize((width, HEIGHT), Image.Resampling.LANCZOS, box=box)
    return width, [min(3, round(v * 3.4 / 255)) for v in image.tobytes()]


def condensed(face, char):
    """An ASCII character of a condensed font, as wide as the font says. The face is eight times as large as the character."""
    length = face.getlength(char)
    width = max(3, round(length / 8))
    image = Image.new("L", (width * 8, HEIGHT * 8))
    ImageDraw.Draw(image).text(((width * 8 - length) / 2, 11 * 8), char, font=face, anchor="ls", fill=255)
    image = image.resize((width, HEIGHT), Image.Resampling.BOX)
    return width, [round((v / 255) ** 0.75 * 3) for v in image.tobytes()]


def main():
    mono_path, han_path, narrow_path, condensed_path = sys.argv[1:5]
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

    drawn = [(code, BOLD if use_bold else REGULAR, bitmap(chr(code), use_bold)) for code, use_bold in sorted(set(wanted))]
    drawn = [(code, face, *glyph) for code, face, glyph in drawn if glyph]
    ascii_marks = [chr(code) for code in range(0x21, 0x7F)]
    narrow_font = ImageFont.truetype(narrow_path, 13)
    for face, width in ((NARROW, 7), (NARROWEST, 6)):
        drawn += [(ord(c), face, width, narrow(narrow_font, c, width)) for c in ascii_marks if c not in ALIKE]
    letter_font = font(han_path, 54, 420)
    # Without the capital I and the small l, which look the same here.
    letters = [c for c in ascii_marks if c.isalpha() and c not in "Il"]
    drawn += [(ord(c), PROPORTIONAL, *proportional(letter_font, c)) for c in letters]

    condensed_font = ImageFont.truetype(condensed_path, 14 * 8)
    condensed_font.set_variation_by_axes([500, 62.5])  # wght, wdth
    drawn += [(ord(c), CONDENSED, *condensed(condensed_font, c)) for c in ascii_marks]

    records = b"".join(struct.pack("<I", code | width << 21 | face << 26) + pack(bits) for code, face, width, bits in drawn)
    target = Path(__file__).parents[2] / "crates/server/src/text_picture/glyphs.bin"
    target.write_bytes(zlib.compress(records, 9))
    print(len(drawn), "characters,", target.stat().st_size, "bytes")


main()
