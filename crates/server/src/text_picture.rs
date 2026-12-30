//! Text as pictures. A picture is billed by its size, so a large text costs less than half as a picture, and the newest
//! Claude models read it as well as the text. What is easy to misread goes along as text under a number.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::ops::Range;
use std::sync::LazyLock;

use harness_types::features::PictureStyle;
use regex::Regex;

pub(crate) mod request;

const WIDTH: usize = 1568;
/// What stays empty at the left and at the right.
const MARGIN: usize = 4;
const CELL: usize = 8;
const GLYPH_HEIGHT: usize = 14;

/// A shorter text stays text. So the model gets the exact characters of a few lines when it prints only those.
const MIN_TOKENS: f64 = 600.0;

/// How many digits a text has for each letter at least, to count as a table of numbers. Such a text stays text: a model
/// that copied tables of coordinates got one value in 200 wrong from pictures, and none from text. Code has far fewer
/// digits, and so have logs and lists of records with names.
const DIGITS_PER_LETTER: f64 = 1.5;

const BACKGROUND: u8 = 0;
const BLACK: u8 = 1;
const BLUE: u8 = 4;
const GREY: u8 = 7;
const RED_ON_YELLOW: u8 = 10;
const YELLOW: u8 = 13;
/// The only shade between the two, because a pixel has 4 bits.
const WHITE_ON_GREEN: u8 = 14;
const GREEN: u8 = 15;

/// A blank between two words in a compact picture.
const NARROW_BLANK: usize = 4;
/// Black marks that leave most of their cell empty. In a compact picture they take the columns of their ink and one more on
/// each side. Letters and digits keep their cells: when those came closer together, Sonnet 5.6 got twice as many lines wrong.
const NARROW_MARKS: &str = ".,:;!|()[]{}`'\"¶";
/// A longer run of blanks is drawn as its length. As text it costs next to nothing, as blank cells as much as letters.
const MAX_BLANKS: usize = 2;
/// Keeps that length apart from a number behind it. Without the gap, and in green on grey, Sonnet 5.6 read three blanks
/// and `49` as 349: so in 30 of 194 such lines, and in none of them since.
const GAP: usize = 6;

/// How a model counts what it reads. For the texts it is what a character of each kind costs, measured on the files of
/// this repository; for the pictures it is what the providers document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Billing {
    Claude,
    Gpt,
    Gemini,
    /// Reckons with the cheapest text and the dearest picture.
    Unknown,
}

impl Billing {
    pub fn of(model: &str) -> Self {
        let model = model.to_ascii_lowercase();
        let is = |family: &str| model.contains(family);
        match () {
            () if is("claude") => Self::Claude,
            () if is("gpt") => Self::Gpt,
            () if is("gemini") => Self::Gemini,
            () => Self::Unknown,
        }
    }

    fn text(self, text: &str) -> f64 {
        let [letter, digit, blank, line_end, wide, other] = match self {
            Self::Claude => [0.343, 0.93, 0.04, 1.09, 1.29, 1.063],
            Self::Gpt | Self::Unknown => [0.205, 1.041, 0.064, 1.17, 0.805, 0.444],
            Self::Gemini => [0.253, 0.944, 0.136, 1.089, 0.662, 0.526],
        };
        let price = |c: char| match c {
            'a'..='z' | 'A'..='Z' => letter,
            '0'..='9' => digit,
            ' ' | '\t' => blank,
            '\n' => line_end,
            c if is_wide(c) => wide,
            _ => other,
        };
        text.chars().map(price).sum()
    }

    fn page(self, height: usize) -> f64 {
        let squares = |side: usize| (WIDTH.div_ceil(side) * height.div_ceil(side)) as f64;
        match self {
            Self::Claude => squares(28),
            Self::Gpt => squares(32) * 1.2,
            // Whatever its size.
            Self::Gemini => 1120.0,
            Self::Unknown => squares(28).max(1120.0),
        }
    }

    /// The height of the largest picture that the model reads without scaling it down.
    fn max_height(self) -> usize {
        if self == Self::Gpt {
            23 * 32
        } else {
            728
        }
    }

    /// The share of its tokens that a text costs at most as a picture. GPT counts so few tokens for a text that a full
    /// page of code saves a third.
    fn max_share(self) -> f64 {
        if self == Self::Gpt {
            0.75
        } else {
            0.6
        }
    }
}

/// A model that gets texts as pictures: how it counts them, and how they are drawn for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Reader {
    billing: Billing,
    style: PictureStyle,
}

impl Reader {
    /// `chosen`: the style that the user wants for this model. Otherwise GPT gets roomy pictures. It takes a picture apart
    /// into squares of 32 pixels, and it got 9% of the lines wrong that an edge between two squares cut through, but 4% of
    /// the others. Two roomy lines fill a square.
    pub fn new(model: &str, chosen: Option<PictureStyle>) -> Self {
        let billing = Billing::of(model);
        let usual = if billing == Billing::Gpt { PictureStyle::Roomy } else { PictureStyle::Standard };
        Self { billing, style: chosen.unwrap_or(usual) }
    }
}

/// What the styles differ in.
#[derive(Clone, Copy)]
struct Layout {
    /// From the top of a line to the top of the next one, in pixels.
    line: usize,
    /// What stays empty above the first line and below the last one.
    margin: usize,
    /// Whether blanks and small marks take only the room that they need.
    is_narrow: bool,
}

impl From<PictureStyle> for Layout {
    fn from(style: PictureStyle) -> Self {
        match style {
            PictureStyle::Roomy => Self { line: 16, margin: 0, is_narrow: false },
            PictureStyle::Standard => Self { line: GLYPH_HEIGHT, margin: 4, is_narrow: false },
            PictureStyle::Compact => Self { line: GLYPH_HEIGHT, margin: 0, is_narrow: true },
        }
    }
}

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

/// `None`: the text is short or a table of numbers, or as pictures it would not cost much less.
pub(crate) fn draw(text: &str, reader: Reader) -> Option<Drawn> {
    let billing = reader.billing;
    let cost = billing.text(text);
    if cost < MIN_TOKENS || is_mostly_numbers(text) {
        return None;
    }
    let layout = Layout::from(reader.style);
    let mut canvas = Canvas::new(layout);
    let mut pieces = Pieces::default();
    for line in text.lines() {
        canvas.line(line.trim_end(), &mut pieces);
    }
    let mut drawn = Drawn { rules: rules(text, &pieces), pieces: pieces.list(), pages: Vec::new() };
    let page_lines = (billing.max_height() - 2 * layout.margin) / layout.line;
    let pages: Vec<_> = canvas.rows.chunks(page_lines * layout.line).collect();
    let pictures: f64 = pages.iter().map(|rows| billing.page(rows.len() + 2 * layout.margin)).sum();
    if pictures + billing.text(&drawn.legend()) > cost * billing.max_share() {
        return None;
    }
    drawn.pages = pages.into_iter().map(|rows| png(rows, layout.margin)).collect();
    Some(drawn)
}

/// The tower in two parts: what the user said and what is pinned, which the next window needs word for word, and the
/// rest, which is an overview.
pub(crate) fn split_tower(tower: &str) -> (String, String) {
    let (mut kept, mut rest) = (String::new(), String::new());
    let mut is_exact = false;
    for line in tower.lines() {
        // The messages are the last part of the tower, and each begins with its number and who wrote it.
        if let Some((speaker, _)) = line.strip_prefix("[#").and_then(|line| line.split_once(']')) {
            is_exact = speaker.ends_with(" USER");
        }
        let part = if is_exact || line.starts_with("- 📌") { &mut kept } else { &mut rest };
        part.push_str(line);
        part.push('\n');
    }
    (kept, rest)
}

/// What a model reads beside the pictures of a result, before the rules that its window does not hold yet.
pub(crate) const RESULT_NOTE: &str = "The pictures below are the text of this result.";

/// The tool description says that an edit may be written from a picture seen long ago.
const WORK_FROM_PICTURES: &str = "Work from them as from text, also many steps later.";

/// The model recalls code from old pictures exactly, but out of habit it reads the file again before it edits, and stops
/// after a change to look at a result that its checks already passed. It leaves both only if it is told so right before
/// its next step, not beside the picture or in the tool description.
pub(crate) const WORK_FROM_MEMORY: &str =
    "[harness] Files shown earlier in this window, also as pictures, can be quoted exactly \
    from memory. Write the next edits from them now, without reading them again: if a file has changed, an old text \
    that no longer fits writes nothing, and the error shows the current lines. Let the same program run the checks \
    and, once they pass, take the step after them; a check that fails stops it there.";

/// What stands in the place of a program that is shown as pictures with its result. A model copies what its earlier
/// calls look like: after a bare "shown as a picture" it handed that in as its next program.
pub(crate) const PROGRAM_IN_PICTURES: &str =
    "[harness: this program ran in full. Afterwards the host moved it into the pictures at the top of its result. \
    Always write a new program in full.]";

/// What a model hears that handed in the words above instead of a program.
pub(crate) const NOT_A_PROGRAM: &str =
    "INVALID_ARGUMENT: nothing ran. This is the note that the host puts in the place of an old program, not a program. \
    Write the program itself.";

/// Shorter programs stay text. They cost little, and as most calls in the history they show the model what a call
/// looks like.
const LONG_PROGRAM_CHARS: usize = 5000;

/// Whether a model handed in the note that stands for an old program.
pub(crate) fn is_program_note(code: &str) -> bool {
    code.trim().trim_matches(['[', ']']) == PROGRAM_IN_PICTURES.trim_matches(['[', ']'])
}

/// What a model reads beside the pictures of a program that it wrote, and between them and what the program printed.
pub(crate) const PROGRAM_NOTE: &str = "The pictures below first show the program that you wrote for this call.";
pub(crate) const PRINTED_NOTE: &str = "What it printed:";

/// A long program that the model wrote for a call, as pictures.
pub(crate) fn draw_program(code: &str, reader: Reader) -> Option<Drawn> {
    code.chars().nth(LONG_PROGRAM_CHARS - 1)?;
    let mut drawn = draw(code, reader)?;
    drawn.rules.insert(0, WORK_FROM_PICTURES);
    Some(drawn)
}

/// The text of a tool result as pictures, and what the host says about a program, which stays text.
pub(crate) fn draw_result(text: &str, reader: Reader) -> Option<(Drawn, &str)> {
    let is_note = |line: &str| line.starts_with("[run_code]") || line.starts_with("[harness_hint:");
    let body: usize = text.split_inclusive('\n').take_while(|line| !is_note(line)).map(str::len).sum();
    let mut drawn = draw(&text[..body], reader)?;
    drawn.rules.insert(0, WORK_FROM_PICTURES);
    Some((drawn, &text[body..]))
}

fn is_mostly_numbers(text: &str) -> bool {
    let count = |is_kind: fn(char) -> bool| text.chars().filter(|&c| is_kind(c)).count() as f64;
    count(|c| c.is_ascii_digit()) >= count(char::is_alphabetic) * DIGITS_PER_LETTER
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
    if text.contains(&" ".repeat(MAX_BLANKS + 1)) {
        rules.push("A white number on a green box stands for that many spaces, it is not part of the text.");
    }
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

/// Wide text in backticks, a full-width bracket beside ASCII, an ASCII mark behind wide text or before a full-width mark
/// (`;；` looks like `;;`), quotes in a row, and the dashes and the minus that look like a hyphen.
static MISREAD: LazyLock<Regex> = LazyLock::new(|| {
    let wide = r"\x{2e80}-\x{9fff}\x{ff00}-\x{ffef}";
    Regex::new(&format!(
        "`[^`]{{0,40}}[{wide}][^`]{{0,40}}`|[!-~]\\s?[（）]|[（）]\\s?[!-~]|[{wide}][,:;!?()]|[,:;!?][\\x{{ff01}}-\\x{{ff5e}}]|[`\"']{{3,}}|`[\"']|[\"']`|[\\x{{2010}}-\\x{{2015}}\\x{{2212}}]+"
    ))
    .expect("pattern of the misread pieces")
});

/// A canvas grows by one line of text at a time. A pixel is an index into the palette.
struct Canvas {
    rows: Vec<[u8; WIDTH]>,
    x: usize,
    /// A glyph stands at the top of its line.
    layout: Layout,
}

impl Canvas {
    fn new(layout: Layout) -> Self {
        Self { rows: Vec::new(), x: 0, layout }
    }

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
        let mut blanks = 0;
        for c in text.chars() {
            if c == ' ' && missing.is_empty() {
                blanks += 1;
                continue;
            }
            self.blanks(std::mem::take(&mut blanks), Some(c));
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
        self.blanks(blanks, None);
        if !missing.is_empty() {
            self.numbered(&missing, pieces);
        }
    }

    fn blanks(&mut self, count: usize, next: Option<char>) {
        if count <= MAX_BLANKS {
            let width = if self.layout.is_narrow { NARROW_BLANK } else { CELL };
            for _ in 0..count {
                self.room(width);
                self.x += width;
            }
            return;
        }
        self.edge();
        count.to_string().chars().for_each(|digit| self.glyph(digit, WHITE_ON_GREEN));
        self.edge();
        if next.is_some_and(|c| c.is_ascii_digit()) {
            self.x += GAP;
        }
    }

    fn numbered(&mut self, piece: &str, pieces: &mut Pieces) {
        for c in format!("‹{}›", pieces.number(piece)).chars() {
            self.glyph(c, RED_ON_YELLOW);
        }
    }

    fn glyph(&mut self, c: char, ink: u8) {
        let paper = match ink {
            RED_ON_YELLOW => Some(YELLOW),
            WHITE_ON_GREEN => Some(GREEN),
            _ => None,
        };
        let bits = GLYPHS.places.get(&(c, paper.is_some())).map(|place| &GLYPHS.bits[place.clone()]);
        let width = bits.map_or(CELL, |bits| bits.len() * 4 / GLYPH_HEIGHT);
        let level = |x: usize, y: usize| {
            let at = y * width + x;
            bits.map_or(0, |bits| bits[at / 4] >> (6 - at % 4 * 2) & 3)
        };
        let mut columns = 0..width;
        if self.layout.is_narrow && paper.is_none() && NARROW_MARKS.contains(c) {
            let is_empty = |&x: &usize| (0..GLYPH_HEIGHT).all(|y| level(x, y) == 0);
            columns.start = (0..width).take_while(is_empty).count().saturating_sub(1);
            columns.end = width - (0..width).rev().take_while(is_empty).count().saturating_sub(1);
        }
        let top = self.room(columns.len());
        for (y, row) in self.rows[top..top + GLYPH_HEIGHT].iter_mut().enumerate() {
            for (x, pixel) in columns.clone().zip(&mut row[self.x..]) {
                let level = level(x, y);
                if level > 0 {
                    *pixel = if ink == WHITE_ON_GREEN && level > 1 { BACKGROUND } else { ink + level - 1 };
                } else if let Some(paper) = paper.filter(|_| y < GLYPH_HEIGHT - 1) {
                    *pixel = paper;
                }
            }
        }
        self.x += columns.len();
    }

    /// One more pixel of the green box. A digit fills its cell, so without it the white would run into the page.
    fn edge(&mut self) {
        let top = self.room(1);
        self.rows[top..top + GLYPH_HEIGHT - 1].iter_mut().for_each(|row| row[self.x] = GREEN);
        self.x += 1;
    }

    /// The top of the row where the next `width` pixels go, which is a new one when they do not fit any more.
    fn room(&mut self, width: usize) -> usize {
        if self.rows.is_empty() || self.x + width > WIDTH - MARGIN {
            self.rows.resize(self.rows.len() + self.layout.line, [BACKGROUND; WIDTH]);
            self.x = MARGIN;
        }
        self.rows.len() - self.layout.line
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
        let size = if head & 1 << 30 == 0 { GLYPH_HEIGHT * 2 } else { GLYPH_HEIGHT * 4 };
        places.insert((char, head >> 31 == 1), at + 4..at + 4 + size);
        at += 4 + size;
    }
    Glyphs { bits, places }
});

fn png(rows: &[[u8; WIDTH]], margin: usize) -> Vec<u8> {
    let height = rows.len() + 2 * margin;
    let blank = [BACKGROUND; WIDTH];
    let margin = || std::iter::repeat_n(&blank, margin);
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

/// The background, three shades of each ink, the yellow behind the numbers of the pieces, and the green behind the
/// numbers of blanks.
fn palette() -> Vec<u8> {
    const WHITE: [u32; 3] = [255; 3];
    const MARKED: [u32; 3] = [255, 232, 120];
    let inks = [(WHITE, [0; 3]), (WHITE, [0, 60, 230]), (WHITE, [150; 3]), (MARKED, [200, 0, 0])];
    let mut colors = WHITE.to_vec();
    for (paper, ink) in inks {
        colors.extend((1..=3).flat_map(|level| (0..3).map(move |i| (paper[i] * (3 - level) + ink[i] * level) / 3)));
    }
    colors.extend(MARKED);
    colors.extend([110, 170, 140, 0, 110, 60]);
    colors.into_iter().map(|value| value as u8).collect()
}

#[cfg(test)]
mod tests;
