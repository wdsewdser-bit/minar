//! Text as pictures. A picture is billed by its size, so a large text costs less than half as a picture, and the newest
//! Claude models read it as well as the text. What is easy to misread goes along as text under a number.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::ops::Range;
use std::sync::LazyLock;

use harness_types::features::PictureStyle;
use regex::Regex;

mod astra;
pub(crate) mod handoff;
pub(crate) mod request;
mod starts;

use starts::Start;

/// The widest picture that every model reads without scaling it down.
const MAX_WIDTH: usize = 1568;
/// What stays empty at the left and at the right.
const MARGIN: usize = 2;
const CELL: usize = 8;
const GLYPH_HEIGHT: usize = 14;
/// A blank needs less room than a letter, and still less between condensed ones.
const BLANK: usize = 6;
const CONDENSED_BLANK: usize = 5;
/// Two of these lines fill a square of GPT, and the line below a full-width mark fits into one.
const ROOMY_LINE: usize = 16;

/// A shorter text stays text. So the model gets the exact characters of a few lines when it prints only those.
const MIN_TOKENS: f64 = 600.0;
/// Claude gets shorter results of tools as pictures too. Opus 5.6 copied 3 of 268 lines of such results wrong, and none
/// from text. One of them was a hash, so a short text with a long hash stays text.
const MIN_RESULT_TOKENS_OF_CLAUDE: f64 = 200.0;
static LONG_HASH: LazyLock<Regex> = LazyLock::new(|| Regex::new("[0-9a-fA-F]{32}").expect("pattern of a long hash"));

/// How many digits a text has for each letter at least, to count as a table of numbers. Such a text stays text: a model
/// that copied tables of coordinates got one value in 200 wrong from pictures, and none from text. Code has far fewer
/// digits, and so have logs and lists of records with names.
const DIGITS_PER_LETTER: f64 = 1.5;

/// Paper and ink, of which a glyph has four levels: the first is the paper. An ink is the place of its paper in the palette.
const COLORS: [([u32; 3], [u32; 3]); 8] = [
    (WHITE, [0; 3]),
    ([253, 233, 249], [103, 12, 78]),
    (WHITE, [150; 3]),
    ([255, 232, 120], [200, 0, 0]),
    ([0, 110, 60], WHITE),
    ([25, 58, 105], WHITE),
    ([255, 244, 214], [148, 38, 17]),
    ([255, 196, 120], [90, 40, 0]),
];
const WHITE: [u32; 3] = [255; 3];
const BLACK: u8 = 0;
const PURPLE_ON_PINK: u8 = 4;
const GREY: u8 = 8;
const RED_ON_YELLOW: u8 = 12;
const WHITE_ON_GREEN: u8 = 16;
const WHITE_ON_NAVY: u8 = 20;
const RED_ON_CREAM: u8 = 24;
const BROWN_ON_ORANGE: u8 = 28;
/// The two rows of the line below a full-width mark: one is solid, and of the other every second pixel is colored.
const UNDERLINES: [[u8; 3]; 2] = [[137, 20, 95], [218, 168, 203]];
const UNDERLINE: u8 = 32;

/// The longest number at the start of a line that gets a box.
const MAX_LABEL: usize = 9;
/// A longer run of blanks is drawn as its length. As text it costs next to nothing, as blank cells as much as letters.
const MAX_BLANKS: usize = 2;
/// Keeps that length apart from a number behind it. Without the gap, and in green on grey, Sonnet 5.6 read three blanks
/// and `49` as 349: so in 30 of 194 such lines, and in none of them since.
const GAP: usize = 6;

/// How a model counts what it reads. For the texts it is what a character of each kind costs, measured on the files of
/// this repository; for the pictures it is what the providers document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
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

    /// The side of the squares that a model takes a picture apart into, in pixels.
    fn square(self) -> usize {
        if self == Self::Gpt {
            32
        } else {
            28
        }
    }

    fn page(self, page: &Page) -> f64 {
        let squares = (page.width.div_ceil(self.square()) * page.height.div_ceil(self.square())) as f64;
        match self {
            Self::Claude => squares,
            Self::Gpt => squares * 1.2,
            // Whatever its size.
            Self::Gemini => 1120.0,
            Self::Unknown => squares.max(1120.0),
        }
    }

    /// The widths that a picture can have, from the widest on.
    fn widths(self) -> impl Iterator<Item = usize> {
        let most = MAX_WIDTH / self.square();
        (most * 2 / 5..=most).rev().step_by(4).map(move |squares| squares * self.square())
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct Reader {
    billing: Billing,
    style: PictureStyle,
    // 参与图片缓存键。换窗数据保持原格式，加载时也不继承试验开关。
    #[serde(skip)]
    single_page: bool,
}

impl Reader {
    /// `chosen`: the style that the user wants for this model. Otherwise GPT gets roomy pictures. It takes a picture apart
    /// into squares of 32 pixels, and it got 9% of the lines wrong that an edge between two squares cut through, but 4% of
    /// the others. Two roomy lines fill a square.
    pub fn new(model: &str, chosen: Option<PictureStyle>) -> Self {
        let billing = Billing::of(model);
        let usual = if billing == Billing::Gpt { PictureStyle::Roomy } else { PictureStyle::Standard };
        Self { billing, style: chosen.unwrap_or(usual), single_page: false }
    }

    pub(crate) fn for_tools(model: &str, wire: &str, chosen: Option<PictureStyle>, enabled: bool) -> Self {
        let single_page = enabled
            && chosen.is_none()
            && model.eq_ignore_ascii_case("gpt-6.3-astra")
            && model.eq_ignore_ascii_case(wire);
        Self { single_page, ..Self::new(model, chosen) }
    }
}

/// The gaps around the box of a line number, in pixels.
#[derive(Clone, Copy)]
struct NumberGaps {
    before: usize,
    after: usize,
    /// Between the box and the length of a run of blanks.
    before_blanks: usize,
}

/// How the text looks for a reader.
#[derive(Clone, Copy)]
struct Layout {
    /// From the top of a line to the top of the next one at least, in pixels.
    line: usize,
    /// How the black ASCII characters look that have a glyph in this face. The others are narrow or else regular. If it is
    /// `Condensed`, the digits on colored paper have it too.
    letters: Face,
    /// The width of a blank.
    blank: usize,
    /// Between the length of a run of blanks and a digit behind it.
    before_digit: usize,
    number: NumberGaps,
    /// Whether a start that lines in a row share is drawn only once.
    shares_starts: bool,
}

impl From<Reader> for Layout {
    fn from(reader: Reader) -> Self {
        let (line, letters) = match reader.style {
            PictureStyle::Roomy => (ROOMY_LINE, Face::Narrow),
            PictureStyle::Standard => (GLYPH_HEIGHT, Face::Narrow),
            PictureStyle::Proportional | PictureStyle::Ditto => (GLYPH_HEIGHT, Face::Proportional),
            PictureStyle::Compact => (GLYPH_HEIGHT, Face::Narrowest),
            // Not with less room between the lines: at 10 to 12 pixels Opus 5.6 thought 4,200 to 9,900 tokens more about
            // a page of code than it saved, and at 12 it took a 14 for a 4.
            PictureStyle::Condensed => (GLYPH_HEIGHT, Face::Condensed),
        };
        let (blank, before_digit) =
            if letters == Face::Condensed { (CONDENSED_BLANK, CONDENSED_BLANK) } else { (BLANK, GAP) };
        // With about the same gap on both sides, Sonnet 5.6 took a number for that of the line before it: it copied the
        // line above in 19 of 5,550 lines, and in 10 once the box stood close to its own line. Only Claude was tried.
        let number = if reader.billing == Billing::Claude {
            NumberGaps { before: 10, after: 1, before_blanks: 4 }
        } else {
            NumberGaps { before: 3, after: 2, before_blanks: GAP }
        };
        Self { line, letters, blank, before_digit, number, shares_starts: reader.style == PictureStyle::Ditto }
    }
}

pub(crate) struct Drawn {
    /// How to read the pictures. Each rule holds for all pictures, so a window needs it once.
    pub rules: Vec<&'static str>,
    /// The text of the numbered pieces, each on a line of its own.
    pub pieces: String,
    /// PNG files.
    pub pages: Vec<Vec<u8>>,
    /// Whether the text has fewer than `MIN_TOKENS`. Behind the pictures of such a result stands `WORK_FROM_MEMORY`.
    pub is_short: bool,
}

impl Drawn {
    pub fn legend(&self) -> String {
        self.rules.join(" ") + &self.pieces
    }
}

/// `None`: the text is short or a table of numbers, or as pictures it would not cost much less.
pub(crate) fn draw(text: &str, reader: Reader) -> Option<Drawn> {
    draw_from(MIN_TOKENS, text, Reader { single_page: false, ..reader })
}

fn draw_from(min_tokens: f64, text: &str, reader: Reader) -> Option<Drawn> {
    let billing = reader.billing;
    let cost = billing.text(text);
    let is_short = cost < MIN_TOKENS;
    if cost < min_tokens || is_mostly_numbers(text) || is_short && LONG_HASH.is_match(text) {
        return None;
    }
    let mut strip = Strip::new(reader.into());
    let mut pieces = Pieces::default();
    let lines: Vec<_> = text.lines().map(|line| Line::from(line.trim_end())).collect();
    let starts = starts::of(&lines, strip.layout);
    let trial = reader.single_page && astra::source(text, &lines);
    let mut spans = Vec::new();
    for (i, (line, &start)) in lines.iter().zip(&starts).enumerate() {
        let is_end_clear = line.label.is_some() && lines.get(i + 1).is_none_or(|next| next.label.is_some());
        let first = strip.marks.len();
        strip.line(line, start, is_end_clear, &mut pieces);
        if trial {
            spans.push(first..strip.marks.len() - usize::from(!is_end_clear));
        }
    }
    let rules = rules(text, &lines, &starts, &pieces);
    let mut drawn = Drawn { rules, pieces: pieces.list(), pages: Vec::new(), is_short };
    let price = |pages: &[Page]| pages.iter().map(|page| billing.page(page)).sum::<f64>();
    let pages = billing
        .widths()
        .map(|width| strip.pages(width, billing))
        .min_by(|a, b| price(a).total_cmp(&price(b)))
        .expect("a width");
    // A window gets each rule once. Charged to every short text, the rules would keep 29% of them text with the standard
    // style and 58% with shared starts.
    let beside = if is_short { billing.text(&drawn.pieces) } else { billing.text(&drawn.legend()) };
    if price(&pages) + beside > cost * billing.max_share() {
        return None;
    }
    if trial {
        if let Some(page) = astra::trial(&lines, &spans, &pages, &drawn.pieces, strip.layout) {
            drawn.pages.push(page);
            return Some(drawn);
        }
    }
    drawn.pages = pages.iter().map(|page| png(page.width, &strip.pixels(page), palette())).collect();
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
/// its next step, not beside the picture or in the tool description. After a short result in pictures Opus 5.6 opened the
/// file again in 3 of 3 tries without these words, and in none of 4 with them behind the pictures.
pub(crate) const WORK_FROM_MEMORY: &str =
    "[harness] Quote files shown earlier in this window, also as pictures, from memory in your next edits, and do not \
    read them again first: an old text that no longer fits writes nothing. Let the same program run the checks and go on.";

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
    let min_tokens = if reader.billing == Billing::Claude { MIN_RESULT_TOKENS_OF_CLAUDE } else { MIN_TOKENS };
    let mut drawn = draw_from(min_tokens, &text[..body], reader)?;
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

/// A line of the text, and the number in front of it, as in a file with line numbers or in the results of a search. The
/// number goes into a box. Before it did, most lines that Sonnet 5.6 got wrong were the line above or below the right one.
struct Line<'a> {
    label: Option<&'a str>,
    text: &'a str,
}

impl<'a> From<&'a str> for Line<'a> {
    fn from(line: &'a str) -> Self {
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        let (label, rest) = line.split_at(digits);
        let text = match rest {
            ":" => Some(""),
            rest => rest.strip_prefix('|').or_else(|| rest.strip_prefix(": ")),
        };
        match text {
            Some(text) if (1..=MAX_LABEL).contains(&digits) => Self { label: Some(label), text },
            _ => Self { label: None, text: line },
        }
    }
}

fn rules(text: &str, lines: &[Line], starts: &[Start], pieces: &Pieces) -> Vec<&'static str> {
    let mut rules = Vec::new();
    if lines.iter().all(|line| line.label.is_none()) {
        rules.push("A grey ¶ ends a line, and long lines wrap at the edge.");
    } else {
        rules.push(
            "A white number on a navy box is the number at the start of a line, with the mark behind it left out. The \
             line goes on up to the next box, also where it wraps at the edge.",
        );
        if lines.iter().skip(1).any(|line| line.label.is_none()) {
            rules.push("Lines without a number end with a grey ¶.");
        }
    }
    if starts.iter().any(|start| matches!(start, Start::Repeated(_))) {
        rules.push(
            "An orange bar marks the end of a start that the next lines share. An orange box 〃 at the start of a line \
             stands for that start: the text of the nearest line above with an orange bar, from its first character, \
             spaces too, up to the bar. Read it in place of the box. The bar is not part of the text.",
        );
    }
    rules.push("Every mark belongs to the text, also the backticks around a word and a comma at the end of a line.");
    if text.contains(&" ".repeat(MAX_BLANKS + 1)) {
        rules.push("A white number on a green box stands for that many spaces, it is not part of the text.");
    }
    if text.contains('\t') {
        rules.push("A grey → is a tab.");
    }
    if text.contains(is_full_width_mark) {
        rules.push("Full-width marks (，：；（）！？) are pink with an underline, ASCII ones are black.");
    }
    if text.contains(MINUS) {
        rules.push("A long red minus is the character − (U+2212), not a hyphen.");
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

/// Quotes in a row, and the dashes that look like a hyphen.
static MISREAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"[`"']{3,}|`["']|["']`|[\x{2010}-\x{2015}]+"#).expect("pattern of the misread pieces")
});
const MINUS: char = '\u{2212}';

/// A character, a blank or the edge of a box.
#[derive(Clone, Copy)]
struct Mark {
    /// The pixels of a glyph. Without them it is only paper.
    bits: &'static [u8],
    ink: u8,
    width: usize,
    /// What stays empty behind it, also where that no longer fits into the picture.
    gap: usize,
    /// Whether it stays on the line of the mark before it.
    is_joined: bool,
}

impl Mark {
    fn height(&self) -> usize {
        if self.ink == PURPLE_ON_PINK {
            ROOMY_LINE
        } else {
            GLYPH_HEIGHT
        }
    }
}

struct Row {
    marks: Range<usize>,
    width: usize,
    height: usize,
}

struct Page {
    rows: Vec<Row>,
    width: usize,
    height: usize,
}

/// A text as one endless line, which is broken once the width of the pictures is known.
struct Strip {
    marks: Vec<Mark>,
    layout: Layout,
    compact_letters: bool,
}

impl Strip {
    fn new(layout: Layout) -> Self {
        Self { marks: Vec::new(), layout, compact_letters: false }
    }

    /// `is_end_clear`: this line and the next one have a number in a box, or it is the last one. So it needs no mark at
    /// its end.
    fn line(&mut self, line: &Line, start: Start, is_end_clear: bool, pieces: &mut Pieces) {
        let mut text = line.text;
        if let Some(label) = line.label {
            self.boxed(label, WHITE_ON_NAVY);
            let NumberGaps { after, before_blanks, .. } = self.layout.number;
            let is_blank_box = !matches!(start, Start::Repeated(_)) && text.starts_with(&" ".repeat(MAX_BLANKS + 1));
            self.gap(if is_blank_box { before_blanks } else { after });
        }
        match start {
            Start::Own => {}
            Start::Shared(end) => {
                self.text(&text[..end], pieces);
                let bar = self.marks.len();
                self.push(&[], BROWN_ON_ORANGE, starts::BAR);
                self.marks[bar].is_joined = true;
                self.gap(starts::GAP);
                text = &text[end..];
            }
            Start::Repeated(end) => {
                self.boxed("〃", BROWN_ON_ORANGE);
                self.gap(starts::GAP);
                text = &text[end..];
            }
        }
        self.text(text, pieces);
        if is_end_clear {
            self.gap(self.layout.number.before);
        } else {
            self.glyph('¶', GREY);
        }
    }

    fn text(&mut self, text: &str, pieces: &mut Pieces) {
        let mut from = 0;
        for piece in MISREAD.find_iter(text) {
            self.plain(&text[from..piece.start()], pieces);
            self.numbered(piece.as_str(), pieces);
            from = piece.end();
        }
        self.plain(&text[from..], pieces);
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
            if joins || !(matches!(c, ' ' | '\t') || GLYPHS.places.contains_key(&(c, Face::Regular))) {
                missing.push(c);
                continue;
            }
            if !missing.is_empty() {
                self.numbered(&std::mem::take(&mut missing), pieces);
            }
            match c {
                ' ' => self.blanks(1, None),
                '\t' => self.glyph('→', GREY),
                MINUS => self.glyph(c, RED_ON_CREAM),
                c if is_full_width_mark(c) => self.glyph(c, PURPLE_ON_PINK),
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
            (0..count).for_each(|_| self.push(&[], BLACK, self.layout.blank));
            return;
        }
        self.boxed(&count.to_string(), WHITE_ON_GREEN);
        if next.is_some_and(|c| c.is_ascii_digit()) {
            self.gap(self.layout.before_digit);
        }
    }

    fn numbered(&mut self, piece: &str, pieces: &mut Pieces) {
        let start = self.marks.len();
        format!("‹{}›", pieces.number(piece)).chars().for_each(|c| self.glyph(c, RED_ON_YELLOW));
        self.join_from(start);
    }

    /// Digits or a 〃 on colored paper, with one more column of it on each side. A digit fills its cell, so without them
    /// the white would run into the page.
    fn boxed(&mut self, text: &str, ink: u8) {
        let start = self.marks.len();
        self.push(&[], ink, 1);
        text.chars().for_each(|c| self.glyph(c, ink));
        self.push(&[], ink, 1);
        self.join_from(start);
    }

    /// Two halves of a number would read as two numbers.
    fn join_from(&mut self, start: usize) {
        self.marks[start + 1..].iter_mut().for_each(|mark| mark.is_joined = true);
    }

    fn glyph(&mut self, c: char, ink: u8) {
        let faces: &[Face] = match ink {
            RED_ON_YELLOW | WHITE_ON_GREEN => &[Face::Bold, Face::Regular],
            BLACK => &[self.layout.letters, Face::Narrow, Face::Regular],
            _ => &[Face::Regular],
        };
        let condensed = Some(Face::Condensed).filter(|&face| {
            face == self.layout.letters || self.compact_letters && ink == BLACK && c.is_ascii_alphabetic()
        });
        let place = condensed.iter().chain(faces).find_map(|&face| GLYPHS.places.get(&(c, face)));
        let bits = place.map_or(&[][..], |place| &GLYPHS.bits[place.clone()]);
        self.push(bits, ink, if bits.is_empty() { CELL } else { bits.len() * 4 / GLYPH_HEIGHT });
    }

    fn push(&mut self, bits: &'static [u8], ink: u8, width: usize) {
        self.marks.push(Mark { bits, ink, width, gap: 0, is_joined: false });
    }

    fn gap(&mut self, width: usize) {
        if let Some(mark) = self.marks.last_mut() {
            mark.gap += width;
        }
    }

    fn rows(&self, width: usize) -> Vec<Row> {
        let mut rows: Vec<Row> = Vec::new();
        let mut x = width;
        for (i, mark) in self.marks.iter().enumerate() {
            let joined = self.marks[i + 1..].iter().take_while(|next| next.is_joined);
            if !mark.is_joined && x + mark.width + joined.map(|next| next.width).sum::<usize>() > width - MARGIN {
                rows.push(Row { marks: i..i, width: 0, height: self.layout.line });
                x = MARGIN;
            }
            x += mark.width;
            let row = rows.last_mut().expect("the first mark is not joined");
            row.marks.end = i + 1;
            row.width = x + MARGIN;
            row.height = row.height.max(mark.height());
            x += mark.gap;
        }
        rows
    }

    /// Pictures of at most this width. One whose lines are all shorter is as wide as they need.
    fn pages(&self, width: usize, billing: Billing) -> Vec<Page> {
        let mut pages: Vec<Page> = Vec::new();
        for row in self.rows(width) {
            let row_width = row.width.next_multiple_of(billing.square());
            match pages.last_mut().filter(|page| page.height + row.height <= billing.max_height()) {
                Some(page) => {
                    page.width = page.width.max(row_width);
                    page.height += row.height;
                    page.rows.push(row);
                }
                None => pages.push(Page { width: row_width, height: row.height, rows: vec![row] }),
            }
        }
        pages
    }

    /// A pixel is an index into the palette.
    fn pixels(&self, page: &Page) -> Vec<u8> {
        let mut pixels = vec![BLACK; page.width * page.height];
        let mut top = 0;
        for row in &page.rows {
            let mut x = MARGIN;
            for mark in &self.marks[row.marks.clone()] {
                let mut lines =
                    pixels[top * page.width..].chunks_mut(page.width).map(|line| &mut line[x..][..mark.width]);
                for (y, line) in lines.by_ref().take(GLYPH_HEIGHT).enumerate() {
                    for (at, pixel) in (y * mark.width..).zip(line) {
                        let level = mark.bits.get(at / 4).map_or(0, |bits| bits >> (6 - at % 4 * 2) & 3);
                        if level > 0 || y < paper_height(mark.ink) {
                            *pixel = mark.ink + level;
                        }
                    }
                }
                if mark.ink == PURPLE_ON_PINK {
                    lines.next().expect("a solid row").fill(UNDERLINE);
                    lines.next().expect("a dotted row").iter_mut().step_by(2).for_each(|pixel| *pixel = UNDERLINE + 1);
                }
                x += mark.width + mark.gap;
            }
            top += row.height;
        }
        pixels
    }
}

/// How many rows of a line the paper of an ink colors. White paper is there already.
fn paper_height(ink: u8) -> usize {
    match ink {
        RED_ON_YELLOW | WHITE_ON_GREEN => GLYPH_HEIGHT - 1,
        BLACK | GREY => 0,
        _ => GLYPH_HEIGHT,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Face {
    Regular,
    Bold,
    /// 7 pixels wide. Only the ASCII characters have it that are hard to take for another one.
    Narrow,
    /// The same at 6 pixels.
    Narrowest,
    /// As wide as the shape needs, as in a book. Only the ASCII letters have it, without `I` and `l`.
    Proportional,
    /// The same from a condensed font. All ASCII characters have it.
    Condensed,
}

/// In the order of the numbers in `glyphs.bin`.
const FACES: [Face; 6] =
    [Face::Regular, Face::Bold, Face::Narrow, Face::Narrowest, Face::Proportional, Face::Condensed];

struct Glyphs {
    bits: Vec<u8>,
    places: HashMap<(char, Face), Range<usize>>,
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
        let char = char::from_u32(head & 0x1f_ffff).expect("a character");
        let width = (head >> 21 & 0x1f) as usize;
        let face = FACES[(head >> 26) as usize];
        let size = (GLYPH_HEIGHT * width).div_ceil(4);
        places.insert((char, face), at + 4..at + 4 + size);
        at += 4 + size;
    }
    Glyphs { bits, places }
});

fn png(width: usize, pixels: &[u8], colors: Vec<u8>) -> Vec<u8> {
    let height = pixels.len() / width;
    let mut lines = Vec::with_capacity(height * (width + 1));
    for line in pixels.chunks(width) {
        lines.push(0);
        lines.extend(line);
    }
    let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    packed.write_all(&lines).expect("memory takes every write");
    let packed = packed.finish().expect("memory takes every write");

    let mut header = Vec::new();
    header.extend((width as u32).to_be_bytes());
    header.extend((height as u32).to_be_bytes());
    // 8 bits for each pixel, which is an index into the palette.
    header.extend([8, 3, 0, 0, 0]);
    let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
    for (name, data) in [(b"IHDR", &header), (b"PLTE", &colors), (b"IDAT", &packed), (b"IEND", &Vec::new())] {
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

fn palette() -> Vec<u8> {
    let mut colors = Vec::new();
    for (paper, ink) in COLORS {
        colors.extend((0..=3).flat_map(|level| (0..3).map(move |i| (paper[i] * (3 - level) + ink[i] * level) / 3)));
    }
    // The digits on green are bold. Their edges are lighter, and the rest is all white.
    let green = usize::from(WHITE_ON_GREEN + 1) * 3;
    colors.splice(green..green + 6, [110, 170, 140, 255, 255, 255]);
    colors.into_iter().map(|value| value as u8).chain(UNDERLINES.into_iter().flatten()).collect()
}

#[cfg(test)]
mod tests;
