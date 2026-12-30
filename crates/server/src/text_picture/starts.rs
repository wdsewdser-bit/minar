//! Lines in a row often share their start: the path in the results of a search, the time in a log, the indent of code.
//! Such a start is drawn once, with a bar at its end, and as a 〃 in the lines below.

use super::{Layout, Line, Pieces, Strip};

/// The width of the bar, in pixels.
pub(super) const BAR: usize = 4;
/// What stays empty behind the bar and behind the box of a 〃.
pub(super) const GAP: usize = 1;
/// The box of a 〃 and the gap behind it.
const BOX: usize = 18 + GAP;

/// A shorter start stays in every line: so many characters without the blanks around it, and so many pixels.
const MIN_CHARS: usize = 6;
const MIN_WIDTH: usize = 40;
/// A model has to find the line with the bar again.
const MAX_LINES: usize = 400;

/// How the start of a line is drawn. The numbers are the bytes of the shared start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Start {
    /// The line shares none.
    Own,
    /// In full, with a bar behind it.
    Shared(usize),
    /// As a 〃.
    Repeated(usize),
}

/// A place where the start of a line can end.
#[derive(Clone, Copy)]
struct Cut {
    /// In bytes.
    end: usize,
    /// Of the start, in pixels.
    width: usize,
}

/// The starts that save the most room together.
pub(super) fn of(lines: &[Line], layout: Layout) -> Vec<Start> {
    let mut starts = vec![Start::Own; lines.len()];
    if !layout.shares_starts {
        return starts;
    }
    // How many bytes each line has in common with the next one.
    let common: Vec<_> = lines.windows(2).map(|pair| common_bytes(pair[0].text, pair[1].text)).collect();
    let with_next = |i: usize| common.get(i).copied().unwrap_or(0);
    let cuts: Vec<_> = lines
        .iter()
        .enumerate()
        .map(|(i, line)| cuts(line.text, with_next(i).max(i.checked_sub(1).map_or(0, with_next)), layout))
        .collect();
    // From each line on: what the best groups save, and how many lines the first of them has and where its start ends.
    let mut best = vec![(0, 1, 0); lines.len() + 1];
    for from in (0..lines.len()).rev() {
        best[from] = (best[from + 1].0, 1, 0);
        // The cuts that all lines of the group have.
        let mut shared = cuts[from].clone();
        for last in from + 1..lines.len().min(from + MAX_LINES) {
            // Before the end of what two lines share, they have the same cuts.
            let has = |cut: &Cut| {
                cut.end <= common[last - 1] && cuts[last].binary_search_by_key(&cut.end, |cut| cut.end).is_ok()
            };
            while shared.last().is_some_and(|cut| !has(cut)) {
                shared.pop();
            }
            let Some(cut) = shared.last() else { break };
            let saved = best[last + 1].0 + (last - from) * (cut.width - BOX) - (BAR + GAP);
            if saved > best[from].0 {
                best[from] = (saved, last + 1 - from, cut.end);
            }
        }
    }
    let mut from = 0;
    while from < lines.len() {
        let (_, count, end) = best[from];
        if count > 1 {
            starts[from] = Start::Shared(end);
            starts[from + 1..from + count].fill(Start::Repeated(end));
        }
        from += count;
    }
    starts
}

/// The places up to a byte where a start can end: between two words, and never between quotes or before a blank, of
/// which a model would lose one. Something follows each of them.
fn cuts(text: &str, most: usize, layout: Layout) -> Vec<Cut> {
    let is_quote = |c| matches!(c, '"' | '\'' | '`');
    let mut cuts = Vec::new();
    let (mut from, mut width) = (0, 0);
    let mut chars = text.char_indices().peekable();
    while let (Some((_, c)), Some(&(end, next))) = (chars.next(), chars.peek()) {
        if end > most {
            break;
        }
        // The last two belong to the character before them.
        let is_inside = c.is_alphanumeric()
            || c == '_'
            || is_quote(c)
            || is_quote(next)
            || matches!(next, ' ' | '\u{fe0f}' | '\u{200d}');
        if is_inside {
            continue;
        }
        let mut strip = Strip::new(layout);
        strip.text(&text[from..end], &mut Pieces::default());
        width += strip.marks.iter().map(|mark| mark.width + mark.gap).sum::<usize>();
        from = end;
        if width >= MIN_WIDTH && text[..end].trim().chars().count() >= MIN_CHARS {
            cuts.push(Cut { end, width });
        }
    }
    cuts
}

fn common_bytes(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(a, b)| a == b).map(|(c, _)| c.len_utf8()).sum()
}
