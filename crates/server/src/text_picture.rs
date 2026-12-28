//! Text as pictures. A picture is billed by its size, so a large text costs less than half as a picture, and the newest
//! Claude models read it as well as the text. What is easy to misread goes along as text under a number.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

const WIDTH: usize = 1568;
const MARGIN: usize = 4;
const CELL: usize = 8;
const LINE: usize = 16;
/// The lines of a full page, which is 728 pixels high: the largest picture that no model scales down.
const PAGE_LINES: usize = 45;

/// A shorter text stays text. So the model gets the exact characters of a few lines when it prints only those.
const MIN_TOKENS: f64 = 1000.0;
/// The share of its tokens that a text costs at most as a picture.
const MAX_SHARE: f64 = 0.6;

const BACKGROUND: u8 = 0;
const BLACK: u8 = 1;
const BLUE: u8 = 4;
const GREY: u8 = 7;
const RED_ON_YELLOW: u8 = 10;
const YELLOW: u8 = 13;

pub(crate) struct Drawn {
    /// How to read the pictures. Each rule holds for all pictures, so a window needs it once.
    pub rules: Vec<&'static str>,
    /// The text of the numbered pieces, each on a line of its own.
    pub pieces: String,
    /// PNG files.
    pub pages: Vec<Vec<u8>>,
}

impl Drawn {
    pub fn legend(&self) -> String {
        self.rules.join(" ") + &self.pieces
    }
}

/// `None`: the text is short, or as pictures it would not cost much less.
pub(crate) fn draw(text: &str) -> Option<Drawn> {
    let cost = tokens(text);
    if cost < MIN_TOKENS {
        return None;
    }
    let mut canvas = Canvas::default();
    let mut pieces = Pieces::default();
    for line in text.lines() {
        canvas.line(line.trim_end(), &mut pieces);
    }
    let mut drawn = Drawn { rules: rules(text, &pieces), pieces: pieces.list(), pages: Vec::new() };
    let pages: Vec<_> = canvas.rows.chunks(PAGE_LINES * LINE).collect();
    let pictures: usize = pages.iter().map(|rows| WIDTH.div_ceil(28) * (rows.len() + 2 * MARGIN).div_ceil(28)).sum();
    if pictures as f64 + tokens(&drawn.legend()) > cost * MAX_SHARE {
        return None;
    }
    drawn.pages = pages.into_iter().map(png).collect();
    Some(drawn)
}

/// What Claude counts for a text, from the measured price of each kind of character.
fn tokens(text: &str) -> f64 {
    let price = |c: char| match c {
        'a'..='z' | 'A'..='Z' => 0.343,
        '0'..='9' => 0.93,
        ' ' | '\t' => 0.04,
        '\n' => 1.09,
        c if is_wide(c) => 1.29,
        _ => 1.063,
    };
    text.chars().map(price).sum()
}

fn is_wide(c: char) -> bool {
    matches!(c, '\u{2e80}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}')
}

fn is_full_width_mark(c: char) -> bool {
    matches!(c, '\u{ff01}'..='\u{ff5e}')
}

fn rules(text: &str, pieces: &Pieces) -> Vec<&'static str> {
    let mut rules = vec![
        "A grey ¶ ends a line, and long lines wrap at the edge. Every mark belongs to the text, also the backticks \
         around a word and a comma at the end of a line.",
    ];
    if text.contains('\t') {
        rules.push("A grey → is a tab.");
    }
    if text.contains(is_full_width_mark) {
        rules.push("Full-width marks (，：；（）！？) are blue, ASCII ones are black.");
    }
    if !pieces.texts.is_empty() {
        rules.push(
            "A red number ‹3› on yellow stands for a piece of the text that is given here: read the piece in its \
             place, never the number.",
        );
    }
    rules
}

/// The pieces that a model misreads in a picture, or that no glyph exists for. Equal ones have the same number.
#[derive(Default)]
struct Pieces {
    texts: Vec<String>,
    numbers: HashMap<String, usize>,
}

impl Pieces {
    fn number(&mut self, piece: &str) -> usize {
        *self.numbers.entry(piece.to_owned()).or_insert_with(|| {
            self.texts.push(piece.to_owned());
            self.texts.len()
        })
    }

    fn list(&self) -> String {
        self.texts.iter().enumerate().map(|(i, piece)| format!("\n‹{}›{piece}", i + 1)).collect()
    }
}

/// Wide text in backticks, a full-width bracket beside ASCII, an ASCII mark behind wide text, and quotes in a row.
static MISREAD: LazyLock<Regex> = LazyLock::new(|| {
    let wide = r"\x{2e80}-\x{9fff}\x{ff00}-\x{ffef}";
    Regex::new(&format!(
        "`[^`]{{0,40}}[{wide}][^`]{{0,40}}`|[!-~]\\s?[（）]|[（）]\\s?[!-~]|[{wide}][,:;!?()]|[`\"']{{3,}}|`[\"']|[\"']`"
    ))
    .expect("pattern of the misread pieces")
});

/// A canvas grows by one line of text at a time. A pixel is an index into the palette.
#[derive(Default)]
struct Canvas {
    rows: Vec<[u8; WIDTH]>,
    x: usize,
}

impl Canvas {
    fn line(&mut self, line: &str, pieces: &mut Pieces) {
        let mut from = 0;
        for piece in MISREAD.find_iter(line) {
            self.plain(&line[from..piece.start()], pieces);
            self.numbered(piece.as_str(), pieces);
            from = piece.end();
        }
        self.plain(&line[from..], pieces);
        self.glyph('¶', GREY);
    }

    fn plain(&mut self, text: &str, pieces: &mut Pieces) {
        let mut missing = String::new();
        for c in text.chars() {
            let joins = !missing.is_empty() && matches!(c, '\u{fe0f}' | '\u{200d}');
            if joins || !(matches!(c, ' ' | '\t') || GLYPHS.places.contains_key(&(c, false))) {
                missing.push(c);
                continue;
            }
            if !missing.is_empty() {
                self.numbered(&std::mem::take(&mut missing), pieces);
            }
            match c {
                '\t' => self.glyph('→', GREY),
                c if is_full_width_mark(c) => self.glyph(c, BLUE),
                c => self.glyph(c, BLACK),
            }
        }
        if !missing.is_empty() {
            self.numbered(&missing, pieces);
        }
    }

    fn numbered(&mut self, piece: &str, pieces: &mut Pieces) {
        for c in format!("‹{}›", pieces.number(piece)).chars() {
            self.glyph(c, RED_ON_YELLOW);
        }
    }

    fn glyph(&mut self, c: char, ink: u8) {
        let bits = GLYPHS.places.get(&(c, ink == RED_ON_YELLOW)).map(|place| &GLYPHS.bits[place.clone()]);
        let width = bits.map_or(CELL, |bits| bits.len() * 4 / LINE);
        if self.rows.is_empty() || self.x + width > WIDTH - MARGIN {
            self.rows.resize(self.rows.len() + LINE, [BACKGROUND; WIDTH]);
            self.x = MARGIN;
        }
        let top = self.rows.len() - LINE;
        for (y, row) in self.rows[top..].iter_mut().enumerate() {
            for (x, pixel) in row[self.x..self.x + width].iter_mut().enumerate() {
                let at = y * width + x;
                let level = bits.map_or(0, |bits| bits[at / 4] >> (6 - at % 4 * 2) & 3);
                if level > 0 {
                    *pixel = ink + level - 1;
                } else if ink == RED_ON_YELLOW && y < LINE - 1 {
                    *pixel = YELLOW;
                }
            }
        }
        self.x += width;
    }
}

struct Glyphs {
    bits: Vec<u8>,
    /// By character and whether it is bold.
    places: HashMap<(char, bool), Range<usize>>,
}

/// `scripts/fonts/glyphs.py` writes the file and says what is in it.
static GLYPHS: LazyLock<Glyphs> = LazyLock::new(|| {
    let mut bits = Vec::new();
    let file = include_bytes!("text_picture/glyphs.bin");
    flate2::read::ZlibDecoder::new(&file[..]).read_to_end(&mut bits).expect("bundled glyphs.bin");
    let mut places = HashMap::new();
    let mut at = 0;
    while at < bits.len() {
        let head = u32::from_le_bytes(bits[at..at + 4].try_into().expect("four bytes"));
        let char = char::from_u32(head & 0x3fff_ffff).expect("a character");
        let size = if head & 1 << 30 == 0 { LINE * 2 } else { LINE * 4 };
        places.insert((char, head >> 31 == 1), at + 4..at + 4 + size);
        at += 4 + size;
    }
    Glyphs { bits, places }
});

fn png(rows: &[[u8; WIDTH]]) -> Vec<u8> {
    let height = rows.len() + 2 * MARGIN;
    let blank = [BACKGROUND; WIDTH];
    let margin = || std::iter::repeat_n(&blank, MARGIN);
    let mut pixels = Vec::with_capacity(height * (WIDTH / 2 + 1));
    for row in margin().chain(rows).chain(margin()) {
        pixels.push(0);
        pixels.extend(row.chunks(2).map(|pair| pair[0] << 4 | pair[1]));
    }
    let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    packed.write_all(&pixels).expect("memory takes every write");
    let packed = packed.finish().expect("memory takes every write");

    let mut header = Vec::new();
    header.extend((WIDTH as u32).to_be_bytes());
    header.extend((height as u32).to_be_bytes());
    // 4 bits for each pixel, which is an index into the palette.
    header.extend([4, 3, 0, 0, 0]);
    let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
    for (name, data) in [(b"IHDR", &header), (b"PLTE", &palette()), (b"IDAT", &packed), (b"IEND", &Vec::new())] {
        file.extend((data.len() as u32).to_be_bytes());
        let mut sum = flate2::Crc::new();
        for part in [&name[..], data] {
            sum.update(part);
            file.extend(part);
        }
        file.extend(sum.sum().to_be_bytes());
    }
    file
}

/// The background, three shades of each ink, and the yellow behind the numbers.
fn palette() -> Vec<u8> {
    const WHITE: [u32; 3] = [255; 3];
    const MARKED: [u32; 3] = [255, 232, 120];
    let inks = [(WHITE, [0; 3]), (WHITE, [0, 60, 230]), (WHITE, [150; 3]), (MARKED, [200, 0, 0])];
    let mut colors = WHITE.to_vec();
    for (paper, ink) in inks {
        colors.extend((1..=3).flat_map(|level| (0..3).map(move |i| (paper[i] * (3 - level) + ink[i] * level) / 3)));
    }
    colors.extend(MARKED);
    colors.into_iter().map(|value| value as u8).collect()
}

#[cfg(test)]
mod tests;
