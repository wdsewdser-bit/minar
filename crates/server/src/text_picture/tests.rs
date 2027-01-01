use super::*;

const CLAUDE: Reader = Reader { billing: Billing::Claude, style: PictureStyle::Standard, single_page: false };

/// The pixels of a page, by the format that `png` writes.
fn pixels(page: &[u8]) -> (usize, usize, Vec<u8>) {
    let number = |at: usize| u32::from_be_bytes(page[at..at + 4].try_into().unwrap()) as usize;
    let (width, height) = (number(16), number(20));
    let at = page.windows(4).position(|name| name == b"IDAT").unwrap();
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(&page[at + 4..at + 4 + number(at - 4)]).read_to_end(&mut raw).unwrap();
    (width, height, raw)
}

#[test]
fn a_large_text_becomes_pages_and_a_short_one_stays_text() {
    let line = "    let range_text = &before_text[range_start..line_offsets[hunk.end]];\n";
    assert!(draw(&line.repeat(12), CLAUDE).is_none());
    let drawn = draw(&line.repeat(300), CLAUDE).unwrap();
    let (width, height, raw) = pixels(&drawn.pages[0]);
    assert_eq!((width % 28, height, raw.len()), (0, 728, 728 * (width + 1)));
    let (_, last, _) = pixels(drawn.pages.last().unwrap());
    assert!(last < 728, "the last page ends below its text");
    assert!(!drawn.legend().contains('‹') && !drawn.legend().contains("pink") && !drawn.legend().contains("tab"));
}

#[test]
fn no_line_of_gpt_lies_across_two_of_its_squares() {
    let line = "    let range_text = &before_text[range_start..line_offsets[hunk.end]];\n";
    let drawn = draw(&line.repeat(300), Reader::new("gpt-6.3-astra", None)).unwrap();
    let (width, height, raw) = pixels(&drawn.pages[0]);
    assert_eq!((width % 32, height), (0, 23 * 32));
    let is_blank = |y: usize| raw[y * (width + 1)..][1..=width].iter().all(|&pixel| pixel == 0);
    assert!((0..height).filter(|y| y % 16 > 13).all(is_blank));
    assert!((0..height / 16).all(|line| (0..14).any(|y| !is_blank(line * 16 + y))));
}

#[test]
fn what_is_easy_to_misread_goes_along_as_text() {
    let text = "开关 `自动记错笔记` 已打开，见 config（默认）；完成 😀👍 然后, 结束 ``` 写作 — 出现\n".repeat(80);
    let legend = draw(&text, CLAUDE).unwrap().legend();
    for piece in ["\n‹1›😀👍\n", "\n‹2›```\n", "\n‹3›—"] {
        assert!(legend.contains(piece), "{piece} in {legend}");
    }
    assert!(!legend.contains("‹4›"), "equal pieces have one number, and the rest is only in the picture");
}

/// The ink of the first line of a text, from its first to its last row.
fn first_line(text: &str) -> Vec<Vec<u8>> {
    let strip = strip(text, CLAUDE);
    let page = &strip.pages(MAX_WIDTH, Billing::Claude)[0];
    strip.pixels(page).chunks(page.width).take(page.rows[0].height).map(<[u8]>::to_vec).collect()
}

#[test]
fn marks_that_look_like_ascii_ones_stand_out() {
    let is_in = |row: &[u8], ink: u8| row.iter().any(|&pixel| (ink..ink + 4).contains(&pixel));
    let mark = first_line("a，b");
    assert_eq!(mark.len(), ROOMY_LINE, "the line below the mark needs room");
    assert!(mark[..GLYPH_HEIGHT].iter().all(|row| is_in(row, PURPLE_ON_PINK)));
    let count = |row: &[u8], color: u8| row.iter().filter(|&&pixel| pixel == color).count();
    assert_eq!([count(&mark[14], UNDERLINE), count(&mark[15], UNDERLINE + 1)], [16, 8]);
    assert_eq!(first_line("a,b").len(), GLYPH_HEIGHT);

    let minus = first_line("−0.5");
    assert!(minus.iter().all(|row| is_in(row, RED_ON_CREAM)));
    assert_eq!(count(&minus[6], RED_ON_CREAM + 3), 12, "it is longer than a hyphen");

    let legend = draw(&"开关已打开，温度是 −0.66 度\n".repeat(80), CLAUDE).unwrap().legend();
    assert!(legend.contains("are pink with an underline") && legend.contains("A long red minus"), "{legend}");
}

fn strip(line: &str, reader: Reader) -> Strip {
    let mut strip = Strip::new(reader.into());
    strip.line(&line.into(), Start::Own, false, &mut Pieces::default());
    strip
}

/// How much room a line takes, with its end mark.
fn length(line: &str, reader: Reader) -> usize {
    strip(line, reader).marks.iter().map(|mark| mark.width + mark.gap).sum()
}

#[test]
fn a_model_gets_its_usual_style_unless_the_user_chose_another() {
    let style = |model, chosen| Reader::new(model, chosen).style;
    assert_eq!(style("gpt-6.3-astra", None), PictureStyle::Roomy);
    assert_eq!(style("claude-opus-5-6", None), PictureStyle::Standard);
    assert_eq!(style("gpt-6.3-astra", Some(PictureStyle::Compact)), PictureStyle::Compact);
}

#[test]
fn the_styles_give_letters_and_lines_more_or_less_room() {
    let reader = |style| Reader::new("claude-opus-5-6", Some(style));
    let room = |line: &str, style| length(line, reader(style)) - length("", reader(style));
    for (style, width) in [(PictureStyle::Roomy, 7), (PictureStyle::Standard, 7), (PictureStyle::Compact, 6)] {
        assert_eq!(room("abc", style), 3 * width, "{style:?}");
        assert_eq!(room("Il1O0{;}", style), 8 * CELL, "{style:?}: these are easy to take for each other");
        assert_eq!(room("a b", style), 2 * width + BLANK, "{style:?}");
        assert_eq!(room("中文", style), 4 * CELL, "{style:?}");
    }
    let code = "    let range_text = &before_text[range_start..line_offsets[hunk.end]];\n".repeat(300);
    // An `i` is narrow and an `m` is wide, while `I`, `l`, digits and marks look as in the standard style.
    let book = |line| room(line, PictureStyle::Proportional);
    assert!(book("i") < book("n") && book("n") < book("m"));
    assert_eq!(book("Il10{;}37~_ 中"), room("Il10{;}37~_ 中", PictureStyle::Standard));
    let area = |style| {
        let pages = draw(&code, reader(style)).unwrap().pages;
        let sizes = pages.iter().map(|page| pixels(page));
        sizes.map(|(width, height, _)| if height > 728 { panic!("{style:?}") } else { width * height }).sum::<usize>()
    };
    let [roomy, standard] = [PictureStyle::Roomy, PictureStyle::Standard].map(area);
    let [proportional, compact] = [PictureStyle::Proportional, PictureStyle::Compact].map(area);
    assert!(area(PictureStyle::Condensed) * 10 < proportional * 9);
    assert!(standard < roomy && proportional.max(compact) < standard, "{roomy} {standard} {proportional} {compact}");
}

#[test]
fn the_condensed_style_has_narrow_digits_and_marks_too() {
    let reader = |style| Reader::new("claude-opus-5-6", Some(style));
    let widths = |line: &str, style| {
        let marks = strip(line, reader(style)).marks;
        marks[..marks.len() - 1].iter().map(|mark| (mark.width, mark.gap)).collect::<Vec<_>>()
    };
    let condensed = |line| widths(line, PictureStyle::Condensed);
    let plain = |widths: &[usize]| widths.iter().map(|&width| (width, 0)).collect::<Vec<_>>();
    assert_eq!(condensed("aimwl({"), plain(&[6, 3, 10, 9, 3, 4, 5]));
    assert_eq!(condensed("0123456789"), plain(&[6; 10]));
    assert_eq!(condensed("a b"), plain(&[6, 5, 7]));
    assert_eq!(condensed("中文，"), widths("中文，", PictureStyle::Standard));
    // A number in a box, a number of blanks with a digit behind it, and a numbered piece.
    assert_eq!(condensed("12|a"), [(1, 0), (6, 0), (6, 0), (1, 1), (6, 0)]);
    assert_eq!(condensed("    7"), [(1, 0), (6, 0), (1, 5), (6, 0)]);
    assert_eq!(condensed("```"), plain(&[8, 6, 8]));
    let height = |style| Layout::from(reader(style)).line;
    assert_eq!(height(PictureStyle::Condensed), height(PictureStyle::Standard));
}

fn starts_of(text: &str) -> Vec<Start> {
    let lines: Vec<_> = text.lines().map(Line::from).collect();
    starts::of(&lines, Reader { style: PictureStyle::Ditto, ..CLAUDE }.into())
}

#[test]
fn a_start_that_lines_share_ends_between_two_words() {
    let path = "crates/server/src/main.rs:";
    let end = path.len();
    let group = format!("{path}10: use a;\n{path}12: use b;\n{path}x: use c;\n");
    assert_eq!(starts_of(&group), [Start::Shared(end), Start::Repeated(end), Start::Repeated(end)]);
    // The numbers in the boxes differ, and the start is behind them.
    let numbered = "7:     let first = 1;\n8:     let first = 2;\n";
    let end = "    let first = ".len();
    assert_eq!(starts_of(numbered), [Start::Shared(end), Start::Repeated(end)]);

    assert_eq!(starts_of("at = 1;\nat = 2;\n"), [Start::Own; 2], "too short");
    assert_eq!(starts_of("                a\n                b\n"), [Start::Own; 2], "only blanks");
    assert_eq!(starts_of("internationalization\ninternationalisation\n"), [Start::Own; 2], "inside a word");
    assert_eq!(starts_of("use std::fs;\nuse std::fs;\n"), [Start::Shared(9), Start::Repeated(9)], "something follows");
    // No cut beside a quote, and none before a blank: in the second text it is the one behind the dot.
    let quoted = "the file: \"a\"\nthe file: \"b\"\n";
    assert_eq!(starts_of(quoted), [Start::Own; 2]);
    let blanks = "src/main.rs:  a\nsrc/main.rs:   b\n";
    assert_eq!(starts_of(blanks), [Start::Shared(9), Start::Repeated(9)]);
}

#[test]
fn the_groups_of_lines_save_the_most_room_together() {
    // The deeper path saves more in its own group than the shorter one in all lines.
    let deep = |i: usize| format!("crates/server/src/text_picture/tests/fixtures/{i}.rs: found\n");
    let flat = |i: usize| format!("crates/server/{i}.toml: found\n");
    let text: String = (0..4).map(deep).chain((0..4).map(flat)).collect();
    let ends = ["crates/server/src/text_picture/tests/fixtures/".len(), "crates/server/".len()];
    let group = |end| [Start::Shared(end), Start::Repeated(end), Start::Repeated(end), Start::Repeated(end)];
    assert_eq!(starts_of(&text), ends.map(group).concat());

    let long = starts_of(&(0..900).map(deep).collect::<String>());
    let bars: Vec<_> = (0..900).filter(|&i| matches!(long[i], Start::Shared(_))).collect();
    assert!(bars.len() == 3 && bars.windows(2).all(|pair| pair[1] - pair[0] <= 400), "{bars:?}");
}

#[test]
fn only_the_ditto_style_draws_a_shared_start_once() {
    let text: String = (0..200).map(|i| format!("crates/server/src/text_picture/{i}.rs: let at = {i};\n")).collect();
    let drawn = |style| draw(&text, Reader { style, ..CLAUDE }).unwrap();
    let [ditto, proportional] = [PictureStyle::Ditto, PictureStyle::Proportional].map(drawn);
    assert!(ditto.legend().contains("An orange box 〃") && !proportional.legend().contains("orange"));
    let size = |drawn: &Drawn| drawn.pages.iter().map(|page| pixels(page)).map(|(w, h, _)| w * h).sum::<usize>();
    assert!(size(&ditto) * 10 < size(&proportional) * 8);
    let flat: String = (0..200).map(|i| format!("{i} files were found in the folder\n")).collect();
    let flat = draw(&flat, Reader { style: PictureStyle::Ditto, ..CLAUDE }).unwrap();
    assert!(!flat.legend().contains("orange"));

    // The bar is 4 pixels wide and never the first mark of a row, and the box of a 〃 is 18.
    let mut strip = Strip::new(Reader { style: PictureStyle::Ditto, ..CLAUDE }.into());
    let line = "crates/server/a.rs".into();
    for start in [Start::Shared(14), Start::Repeated(14)] {
        strip.line(&line, start, false, &mut Pieces::default());
    }
    let orange: Vec<_> = strip.marks.iter().filter(|mark| mark.ink == BROWN_ON_ORANGE).collect();
    assert_eq!(orange.iter().map(|mark| mark.width + mark.gap).collect::<Vec<_>>(), [5, 1, 16, 2]);
    assert!(orange[0].is_joined && !orange[1].is_joined);
}

#[test]
fn a_long_run_of_blanks_takes_the_place_of_its_length() {
    let room = |line: &str| length(line, CLAUDE) - length("ab", CLAUDE);
    assert_eq!(["a  b", "a   b", "a            b"].map(room), [2 * BLANK, CELL + 2, 2 * CELL + 2]);
    // An 8 has no narrow glyph.
    assert_eq!(length("a   8", CLAUDE), length("a   Q", CLAUDE) + GAP, "the length would look like a part of the 8");
    let rule = "stands for that many spaces";
    let code = "if a {\n            b();\n}\n".repeat(200);
    assert!(draw(&code, CLAUDE).unwrap().legend().contains(rule));
    let flat = "let range = before[start..end]; // the hunk\n".repeat(200);
    assert!(!draw(&flat, CLAUDE).unwrap().legend().contains(rule));
}

#[test]
fn a_number_at_the_start_of_a_line_gets_a_box() {
    let label = |line| Line::from(line).label;
    for line in ["105:     let at = 1;", "105|    let at = 1;", "105:", "105|"] {
        assert_eq!(label(line), Some("105"), "{line}");
    }
    for line in ["", "105", "105 files", "10:42 started", "src/a.rs:105: let", " 105: x", "1766000000000: x"] {
        assert_eq!(label(line), None, "{line}");
        assert_eq!(Line::from(line).text, line);
    }

    let legend = |text: String| draw(&text, CLAUDE).unwrap().legend();
    let numbered = legend((1..200).map(|i| format!("{i}: let range = before[start..end]; // the hunk\n")).collect());
    assert!(numbered.contains("navy box") && !numbered.contains('¶'));
    let mixed =
        legend((1..100).map(|i| format!("{i}: let range = before[start..end];\nthe hunk of a file\n")).collect());
    assert!(mixed.contains("navy box") && mixed.contains("Lines without a number end with a grey ¶."));
    let plain = legend("let range = before[start..end]; // the hunk\n".repeat(200));
    assert!(!plain.contains("navy box") && plain.contains("A grey ¶ ends a line"));

    // White digits on navy fill the start of each line, and the last column of the box is still navy.
    let drawn = draw(&"105: let range = before[start..end]; // the hunk\n".repeat(200), CLAUDE).unwrap();
    let (page_width, _, raw) = pixels(&drawn.pages[0]);
    let row = &raw[(page_width + 1) * 5 + 1..][MARGIN..];
    let width = 3 * CELL + 2;
    assert!(row[..width].iter().all(|&pixel| pixel >= WHITE_ON_NAVY) && row[width - 1] == WHITE_ON_NAVY);
    assert_eq!(row[width], 0);
}

#[test]
fn for_claude_a_number_stands_closer_to_its_own_line_than_to_the_one_before() {
    let gaps = |text: &str, model| {
        let mut strip = Strip::new(Reader::new(model, None).into());
        strip.line(&Line::from(text), Start::Own, true, &mut Pieces::default());
        let gaps: Vec<_> = strip.marks.iter().map(|mark| mark.gap).filter(|&gap| gap > 0).collect();
        gaps
    };
    assert_eq!(gaps("105: abc", "claude-opus-5-6"), [1, 10]);
    assert_eq!(gaps("105:     abc", "claude-opus-5-6"), [4, 10]);
    assert_eq!(gaps("105: abc", "gpt-6.3-astra"), [2, 3]);
}

#[test]
fn an_empty_line_between_numbered_ones_has_an_end_mark() {
    let text =
        |between: &str| format!("1: let range = before[start..end];\n{between}2: the hunk of a file\n").repeat(100);
    let legend = draw(&text("\n"), CLAUDE).unwrap().legend();
    assert!(legend.contains("Lines without a number end with a grey ¶."));
    let greys = |text: String| {
        let pages = draw(&text, CLAUDE).unwrap().pages;
        pages.iter().flat_map(|page| pixels(page).2).filter(|pixel| (GREY + 1..GREY + 4).contains(pixel)).count()
    };
    assert_eq!(greys(text("")), 0);
    assert!(greys(text("\n")) > 0);
}

#[test]
fn a_number_in_a_box_is_never_split_at_the_edge() {
    let width = MAX_WIDTH;
    for boxed in ["            b", "```"] {
        for free in 0..2 {
            // An `O` has no narrow glyph.
            let line = format!("{}{boxed}", "O".repeat((width - 2 * MARGIN) / CELL - free));
            let strip = strip(&line, CLAUDE);
            let rows = strip.rows(width);
            let is_colored = |row: &Row| strip.marks[row.marks.clone()].iter().any(|mark| mark.ink >= RED_ON_YELLOW);
            assert_eq!([&rows[0], &rows[1]].map(is_colored), [false, true], "{boxed:?} with {free} cells left");
            assert!(rows.iter().all(|row| row.width <= width));
        }
    }
}

#[test]
fn a_picture_is_as_wide_as_it_is_cheapest() {
    let line = "    let range_text = &before_text[range_start..line_offsets[hunk.end]];\n";
    for model in ["claude-opus-5-6", "gpt-6.3-astra"] {
        let reader = Reader::new(model, None);
        let mut strip = Strip::new(reader.into());
        (0..100).for_each(|_| strip.line(&line.into(), Start::Own, false, &mut Pieces::default()));
        let price =
            |width| strip.pages(width, reader.billing).iter().map(|page| reader.billing.page(page)).sum::<f64>();
        let drawn = draw(&line.repeat(100), reader).unwrap();
        let paid: f64 = drawn
            .pages
            .iter()
            .map(|page| pixels(page))
            .map(|(width, height, _)| reader.billing.page(&Page { rows: Vec::new(), width, height }))
            .sum();
        assert!(reader.billing.widths().all(|width| width <= MAX_WIDTH && price(width) >= paid), "{model}");
        assert!(price(MAX_WIDTH) > paid, "{model}: its last picture would be mostly empty");
    }
}

#[test]
fn a_text_that_would_not_get_cheaper_stays_text() {
    // Every line has another piece without a glyph.
    let text: String = (0..900u32).map(|i| format!("{}\n", char::from_u32(0x1f300 + i % 700).unwrap())).collect();
    assert!(Billing::Claude.text(&text) > 1500.0);
    assert!(draw(&text.repeat(2), CLAUDE).is_none());
}

#[test]
fn a_table_of_numbers_stays_text() {
    let is_drawn = |line: &str| draw(&line.repeat(120), CLAUDE).is_some();
    let stones =
        "  ['gate', 2, 'roll', 92, 63, [[-0.99,0.13],[1.19,0.18]], [[1,1.06,0.5],[0,0.44,0.2],[1,-0.37,-0.57]]],\n";
    assert!(!is_drawn(stones));
    for line in [
        "S13-ba0642b76988-0278|1|assets:travel-clearing|-675045|posted\n",
        "2026-03-01T00:45:32Z retention_remove run=k000475 pkg=lotus-gateway ver=1.1.0-rc.3 worker=w4\n",
        "105:    let at = 24 + self.rows.len() * 14; // 14 pixels for each line\n",
    ] {
        assert!(is_drawn(line), "{line}");
    }
}

#[test]
fn each_model_counts_in_its_own_way() {
    for (model, billing) in [
        ("claude-opus-5-6[1m]", Billing::Claude),
        ("gpt-6.3-astra", Billing::Gpt),
        ("gemini-4-hydrogen", Billing::Gemini),
        ("qwen-max", Billing::Unknown),
    ] {
        assert_eq!(Billing::of(model), billing);
    }
    let page = |billing: Billing| billing.page(&Page { rows: Vec::new(), width: 1568, height: 728 }).ceil();
    assert_eq!([Billing::Claude, Billing::Gpt, Billing::Gemini].map(page), [1456.0, 1353.0, 1120.0]);

    let drawn =
        |text: &str| ["claude", "gpt", "gemini", "qwen"].map(|model| draw(text, Reader::new(model, None)).is_some());
    let code = "    let range_text = &before_text[range_start..line_offsets[hunk.end]];\n";
    assert_eq!(drawn(&code.repeat(60)), [true, true, false, false], "a short page costs Gemini as much as a full one");
    assert_eq!(drawn(&code.repeat(300)), [true; 4]);
    assert_eq!(drawn(&"把大段文字画成图片可以省下很多输入。".repeat(900)), [true; 4]);
}

#[test]
fn every_common_character_has_a_glyph() {
    for c in "azAZ09~|\u{b6}→─├│…“”，。；：（）！？、《》中文繁體鍵盤かな‹›".chars()
    {
        assert!(GLYPHS.places.contains_key(&(c, Face::Regular)), "{c}");
    }
    assert!("‹›0123456789".chars().all(|c| GLYPHS.places.contains_key(&(c, Face::Bold))));
    assert!(('!'..='~').all(|c| GLYPHS.places.contains_key(&(c, Face::Regular))));
    for face in [Face::Narrow, Face::Narrowest] {
        assert!("aekz347~_".chars().all(|c| GLYPHS.places.contains_key(&(c, face))));
    }
    assert!(('!'..='~').all(|c| GLYPHS.places.contains_key(&(c, Face::Condensed))));
    let letters = ('!'..='~').filter(|&c| GLYPHS.places.contains_key(&(c, Face::Proportional)));
    assert!(letters.eq(('A'..='Z').chain('a'..='z').filter(|&c| c != 'I' && c != 'l')));
}

/// Writes the pictures of a file, to look at them: TEXT_PICTURE_IN=code.txt TEXT_PICTURE_OUT=folder/code
/// TEXT_PICTURE_MODEL=claude, and TEXT_PICTURE_STYLE=compact for another style than the usual one.
#[test]
#[ignore = "writes files"]
fn pictures_of_a_file() {
    let (from, to) = (std::env::var("TEXT_PICTURE_IN").unwrap(), std::env::var("TEXT_PICTURE_OUT").unwrap());
    let style = std::env::var("TEXT_PICTURE_STYLE").ok().map(|name| serde_json::from_value(name.into()).unwrap());
    let reader = Reader::new(&std::env::var("TEXT_PICTURE_MODEL").unwrap(), style);
    let drawn = draw(&std::fs::read_to_string(from).unwrap(), reader).unwrap();
    std::fs::write(format!("{to}.legend.txt"), drawn.legend()).unwrap();
    for (i, page) in drawn.pages.iter().enumerate() {
        std::fs::write(format!("{to}.page{i}.png"), page).unwrap();
    }
}

#[test]
fn claude_gets_short_results_as_pictures_but_not_their_hashes() {
    let line = "let range = before[start..end];\n";
    let short = line.repeat(20);
    assert!((MIN_RESULT_TOKENS_OF_CLAUDE..MIN_TOKENS).contains(&Billing::Claude.text(&short)));
    let (drawn, _) = draw_result(&short, CLAUDE).unwrap();
    assert!(drawn.is_short && !draw_result(&line.repeat(300), CLAUDE).unwrap().0.is_short);
    assert!(draw_result(&line.repeat(8), CLAUDE).is_none(), "a few lines");
    assert!(draw(&short, CLAUDE).is_none(), "not a result");
    let gpt = Reader::new("gpt-6.3-astra", None);
    assert!(draw_result(&line.repeat(30), gpt).is_none() && draw_result(&line.repeat(300), gpt).is_some());

    let hash = "8322cf3c1e24322e7f58c6d60f253084a27c440c";
    assert!(draw_result(&format!("{short}{hash}\n"), CLAUDE).is_none());
    assert!(draw_result(&format!("{short}{}\n", &hash[..12]), CLAUDE).is_some());
    assert!(draw_result(&format!("{}{hash}\n", line.repeat(300)), CLAUDE).is_some(), "as before");
}

const ASTRA: &str = "gpt-6.3-astra";

fn numbered(count: usize) -> String {
    let lines: String =
        (1..=count).map(|i| format!("{i}|    let owner_name = records[index].owner_name.clone();\n")).collect();
    format!("src/source.rs\n{lines}[#80]\n[harness_hint: exact note]")
}

#[test]
fn single_page_needs_opt_in_and_the_same_default_astra_route() {
    let plain = Reader::new(ASTRA, None);
    assert_eq!(Reader::for_tools(ASTRA, ASTRA, None, false), plain);
    assert_eq!(Reader::for_tools(ASTRA, "gpt-6-luna", None, true), plain);
    assert_eq!(Reader::for_tools(ASTRA, ASTRA, Some(PictureStyle::Roomy), true), plain);
    assert_eq!(Reader::for_tools("gpt-6", "gpt-6", None, true), Reader::new("gpt-6", None));
    let reader = Reader::for_tools(ASTRA, ASTRA, None, true);
    assert_ne!(reader, plain);
    let saved = serde_json::to_value(reader).unwrap();
    assert_eq!(saved, serde_json::to_value(plain).unwrap());
    assert_eq!(serde_json::from_value::<Reader>(saved).unwrap(), plain);
}

#[test]
fn numbered_source_saves_tiles_with_the_same_legend_and_receipt() {
    let text = numbered(120);
    let read = |enabled| Reader::for_tools(ASTRA, ASTRA, None, enabled);
    let (stock, notes) = draw_result(&text, read(false)).unwrap();
    let (new, after) = draw_result(&text, read(true)).unwrap();
    assert_eq!(notes, "[harness_hint: exact note]");
    assert_eq!((new.legend(), after), (stock.legend(), notes));
    let tiles = |d: &Drawn| {
        d.pages
            .iter()
            .map(|p| {
                let (w, h, _) = pixels(p);
                w.div_ceil(32) * h.div_ceil(32)
            })
            .sum::<usize>()
    };
    assert_eq!(new.pages.len(), 1);
    assert!(tiles(&new) + 24 <= tiles(&stock) && tiles(&new) * 100 <= tiles(&stock) * 95);
    assert_eq!(draw_result(&text, read(true)).unwrap().0.pages, new.pages);
    assert_eq!(draw(&text, read(true)).unwrap().pages, draw(&text, read(false)).unwrap().pages);

    // h.read 可以一次打印多个连续片段，标题与回执都留在原位。
    let ranges = text
        .replace("src/source.rs", "src/source.rs 1-60/200 rev ab12cd34")
        .replace("\n61|", "\n\nsrc/source.rs 61-120/200 rev ab12cd34\n61|")
        .replace('|', ": ");
    let before = draw_result(&ranges, read(false)).unwrap();
    let after = draw_result(&ranges, read(true)).unwrap();
    assert_eq!((after.0.legend(), after.1), (before.0.legend(), before.1));
    assert!(tiles(&after.0) < tiles(&before.0));
}

#[test]
fn unsupported_or_multipage_results_keep_roomy_bytes() {
    let body = numbered(90);
    for text in [
        numbered(240),
        body.replace("30|", "31|"),
        body.replace("src/source.rs", "[truncated result]"),
        body.replace("owner_name", "变量名称"),
        body.replace("records", "0123456789abcdef0123456789abcdef"),
    ] {
        let get = |on| draw_result(&text, Reader::for_tools(ASTRA, ASTRA, None, on)).map(|(d, _)| d.pages);
        let stock = get(false).unwrap();
        assert_eq!(get(true).unwrap(), stock);
    }
    assert!(draw_result(&numbered(3), Reader::for_tools(ASTRA, ASTRA, None, true)).is_none());
}
