//! 仅在一张图能容纳完整编号源码时试排。保留 Roomy 的纵向网格、符号和图例。
use super::*;

// 只试排连续编号的源码片段。每段可带文件名或 h.read 标题，末尾可有工具回执。
pub(super) fn source(text: &str, lines: &[Line<'_>]) -> bool {
    static FILE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[\w./\\-]+\.[A-Za-z][\w-]{0,11}(?: [0-9]+-[0-9]+/[0-9]+ rev [0-9a-f]{8})?$").unwrap()
    });
    static CODE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r";|[{},]$|=>|::|^(?:if |def |let |fn |class |return |from |import |async |pub |const )").unwrap()
    });
    if !(8..=242).contains(&lines.len()) || text.len() > 262144 || LONG_HASH.is_match(text) {
        return false;
    }
    let (mut numbered, mut code, mut wide, mut next) = (0, 0, 0, None);
    for (i, line) in lines.iter().enumerate() {
        if line.text.chars().count() > 384 {
            return false;
        }
        if let Some(n) = line.label.and_then(|s| s.parse::<usize>().ok()) {
            if next.is_some_and(|expected| n != expected) {
                return false;
            }
            next = Some(n + 1);
            numbered += 1;
            code += usize::from(CODE.is_match(line.text.trim()));
            wide += usize::from(line.text.contains(is_wide));
        } else if FILE.is_match(line.text) && lines.get(i + 1).is_some_and(|l| l.label.is_some()) {
            next = None;
        } else if line.text.is_empty() && next.is_some() && lines.get(i + 1).is_some_and(|l| FILE.is_match(l.text)) {
            continue;
        } else if i + 1 != lines.len()
            || !line.text.strip_prefix("[#").and_then(|s| s.strip_suffix(']')).is_some_and(|n| n.parse::<u64>().is_ok())
        {
            return false;
        }
    }
    (8..=240).contains(&numbered)
        && numbered * 5 >= lines.len() * 4
        && wide * 20 <= numbered
        && code * 10 >= numbered * 3
}

// 把行号、缩进与开头 112 像素的正文放在一起，末尾不足 24 像素的片段也不单独换排。
fn protect(marks: &mut [Mark]) {
    let body = marks
        .iter()
        .take_while(|m| matches!(m.ink, WHITE_ON_NAVY | WHITE_ON_GREEN) || m.ink == BLACK && m.bits.is_empty())
        .count();
    let count = marks.len();
    let (mut lead, mut gap) = (0, 0);
    let mut left = marks.iter().map(|m| m.width + m.gap).sum::<usize>() - marks.last().map_or(0, |m| m.gap);
    for (i, mark) in marks.iter_mut().enumerate() {
        if i != 0 && (lead < 112 || left < 24) {
            mark.is_joined = true;
        }
        if i >= body {
            lead += gap + mark.width;
            gap = mark.gap;
        }
        if i + 1 < count {
            left -= mark.width + mark.gap;
        }
    }
}

// 用真实间距测量不可断开的字组。容量不足时整块使用原图。
fn layout(strip: &Strip, width: usize) -> Option<Vec<Page>> {
    let marks = &strip.marks;
    let mut pages: Vec<Page> = vec![];
    let mut start = 0;
    while start < marks.len() {
        if pages.last().is_none_or(|p| p.height + ROOMY_LINE > Billing::Gpt.max_height()) {
            pages.push(Page { rows: vec![], width: 0, height: 0 });
        }
        let page = pages.last_mut()?;
        page.height += ROOMY_LINE;
        let mut x = 2 * MARGIN;
        let (mut end, mut used) = (start, 0);
        for (idx, m) in marks[start..].iter().enumerate() {
            x += m.width;
            if x > width {
                break;
            }
            let next = start + idx + 1;
            if marks.get(next).is_none_or(|n| !n.is_joined) {
                (end, used) = (next, x);
            }
            x += m.gap;
        }
        if end == start {
            return None;
        }
        page.width = page.width.max(used.next_multiple_of(32));
        page.rows.push(Row { marks: start..end, width: used, height: ROOMY_LINE });
        start = end;
    }
    Some(pages)
}

fn folds(spans: &[Range<usize>], pages: &[Page]) -> usize {
    let cuts: Vec<_> = pages.iter().flat_map(|p| p.rows.iter().map(|r| r.marks.end)).collect();
    spans.iter().filter(|s| cuts.iter().any(|&end| s.start < end && end < s.end)).count()
}

fn tiles(pages: &[Page]) -> usize {
    pages.iter().map(|p| p.width.div_ceil(32) * p.height.div_ceil(32)).sum()
}

fn rank(spans: &[Range<usize>], pages: &[Page]) -> usize {
    let crosses = pages
        .iter()
        .filter_map(|p| p.rows.last())
        .filter(|r| spans.iter().any(|s| s.start < r.marks.end && r.marks.end < s.end))
        .count();
    folds(spans, pages) + 6 * crosses
}

pub(super) fn trial(
    lines: &[Line<'_>],
    old: &[Range<usize>],
    original: &[Page],
    legend: &str,
    full: Layout,
) -> Option<Vec<u8>> {
    if original.len() > 2 {
        return None;
    }
    let mut strip = Strip::new(full);
    let mut pieces = Pieces::default();
    let mut spans = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        // 按正文长度选择英文宽度，长行、标点、行号和非正文保持原字形。
        let body = line.text.trim();
        strip.compact_letters = line.label.is_some() && !body.is_empty() && body.chars().count() < 72;
        strip.layout = if strip.compact_letters {
            Layout { blank: CONDENSED_BLANK, before_digit: CONDENSED_BLANK, ..full }
        } else {
            full
        };
        let clear = line.label.is_some() && lines.get(i + 1).is_none_or(|next| next.label.is_some());
        let first = strip.marks.len();
        strip.line(line, Start::Own, clear, &mut pieces);
        let end = strip.marks.len() - usize::from(!clear);
        protect(&mut strip.marks[first..end]);
        if !clear && end > first {
            strip.marks[end].is_joined = true;
        }
        spans.push(first..end);
    }
    if pieces.list() != legend {
        return None;
    }
    // 在最省图块的 2% 范围内选折行更少的布局。最优方案仍需翻页时，不强行塞进单页。
    let choices: Vec<_> = (37..=MAX_WIDTH / 32).rev().filter_map(|w| layout(&strip, w * 32)).collect();
    let min = choices.iter().map(|p| tiles(p)).min()?;
    let best =
        choices.iter().filter(|p| tiles(p) * 100 <= min * 102).min_by_key(|p| (rank(&spans, p), tiles(p), p.len()))?;
    let [page] = best.as_slice() else { return None };
    if tiles(best) * 100 > tiles(original) * 95
        || tiles(best) + 24 > tiles(original)
        || folds(&spans, best) > folds(old, original)
    {
        return None;
    }
    Some(render(&strip, page, &spans))
}

// 交替底色和行底标记跟随源码行。折行延续同一颜色，不覆盖原有下划线。
fn render(strip: &Strip, page: &Page, spans: &[Range<usize>]) -> Vec<u8> {
    // 标准调色板后依次追加两组四级字色、两种行号标记和两种行底色。
    const BAND: u8 = UNDERLINE + UNDERLINES.len() as u8;
    const ALERT: u8 = BAND + 4;
    const LABEL: u8 = ALERT + 4;
    const GUIDE: u8 = LABEL + 2;
    let mut pixels = strip.pixels(page);
    let bang = GLYPHS.places.get(&('!', Face::Narrow)).or_else(|| GLYPHS.places.get(&('!', Face::Regular)));
    let mut i = 0;
    for (row, r) in page.rows.iter().enumerate() {
        let mut x = MARGIN;
        let top = row * ROOMY_LINE * page.width;
        for pos in r.marks.clone() {
            if i + 1 < spans.len() && pos >= spans[i + 1].start {
                i += 1;
            }
            let m = &strip.marks[pos];
            let alert = m.ink == BLACK && bang.is_some_and(|range| std::ptr::eq(m.bits, &GLYPHS.bits[range.clone()]));
            let fill = if alert {
                ALERT
            } else if i % 2 == 0 {
                BAND
            } else {
                0
            };
            let end = x + m.width;
            let far = if alert { end } else { (end + m.gap).min(page.width) };
            if fill != 0 {
                for y in 0..GLYPH_HEIGHT {
                    let left = top + y * page.width;
                    for p in &mut pixels[left + x..left + far] {
                        if *p < 4 {
                            *p += fill;
                        }
                    }
                }
            }
            if pos < spans[i].end && strip.marks[spans[i].start].ink == WHITE_ON_NAVY {
                let right = if pos + 1 < spans[i].end && pos + 1 < r.marks.end { end + m.gap } else { end };
                for column in x..right {
                    let label = m.ink == WHITE_ON_NAVY && column < end;
                    let ink = (if label { LABEL } else { GUIDE }) + (i % 2) as u8;
                    let p = top + GLYPH_HEIGHT * page.width + column;
                    if pixels[p] == BLACK {
                        pixels[p] = ink;
                    }
                    if label && pixels[p + page.width] == BLACK {
                        pixels[p + page.width] = ink;
                    }
                }
            }
            x = end + m.gap;
        }
    }
    let mut colors = palette();
    for (paper, ink) in [([222u32, 240, 252], [0u32, 0, 0]), ([255u32, 199, 178], [105u32, 0, 20])] {
        for a in 0..4 {
            colors.extend((0..3).map(|c| ((paper[c] * (3 - a) + ink[c] * a) / 3) as u8));
        }
    }
    // 末两色为盲读样本保留，使相同内容可以直接核对 PNG 的校验值。
    colors.extend([41, 106, 182, 10, 135, 123, 137, 184, 224, 134, 201, 193, 185, 216, 241, 194, 226, 221]);
    png(page.width, &pixels, colors)
}
