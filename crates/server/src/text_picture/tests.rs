use super::*;

const CLAUDE: Reader = Reader { billing: Billing::Claude, style: PictureStyle::Standard };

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
    assert_eq!(drawn.pages.len(), 3);
    let (width, height, raw) = pixels(&drawn.pages[0]);
    assert_eq!((width, height, raw.len()), (1568, 722, 722 * 785));
    let (_, last, _) = pixels(&drawn.pages[2]);
    assert!(last < 722, "the last page ends below its text");
    assert!(!drawn.legend().contains('‹') && !drawn.legend().contains("blue") && !drawn.legend().contains("tab"));
}

#[test]
fn no_line_of_gpt_lies_across_two_of_its_squares() {
    let line = "    let range_text = &before_text[range_start..line_offsets[hunk.end]];\n";
    let drawn = draw(&line.repeat(300), Reader::new("gpt-6.3-astra", None)).unwrap();
    let (width, height, raw) = pixels(&drawn.pages[0]);
    assert_eq!((width, height), (1568, 23 * 32));
    let is_blank = |y: usize| raw[y * 785..][1..785].iter().all(|&pair| pair == 0);
    assert!((0..height).filter(|y| y % 16 > 13).all(is_blank));
    assert!((0..height / 16).all(|line| (0..14).any(|y| !is_blank(line * 16 + y))));
}

#[test]
fn what_is_easy_to_misread_goes_along_as_text() {
    let text =
        "开关 `自动记错笔记` 已打开，见 config（默认）；完成 😀👍 然后, 结束 ``` −0.66 写作 ;；出现\n".repeat(80);
    let legend = draw(&text, CLAUDE).unwrap().legend();
    for piece in ["‹1›`自动记错笔记`\n", "›g（\n", "›😀👍\n", "›后,\n", "›```\n", "›−", "›;；"]
    {
        assert!(legend.contains(piece), "{piece} in {legend}");
    }
    assert_eq!(legend.matches("自动记错笔记").count(), 1, "equal pieces have one number");
    assert!(legend.contains("are blue"));
}

/// Where a line ends, with its end mark.
fn end_of(line: &str, style: PictureStyle) -> usize {
    let mut canvas = Canvas::new(style.into());
    canvas.line(line, &mut Pieces::default());
    canvas.x
}

#[test]
fn a_model_gets_its_usual_style_unless_the_user_chose_another() {
    let style = |model, chosen| Reader::new(model, chosen).style;
    assert_eq!(style("gpt-6.3-astra", None), PictureStyle::Roomy);
    assert_eq!(style("claude-opus-5-6", None), PictureStyle::Standard);
    assert_eq!(style("gpt-6.3-astra", Some(PictureStyle::Compact)), PictureStyle::Compact);
}

#[test]
fn the_styles_give_the_same_letters_more_or_less_room() {
    let room = |line: &str, style| end_of(line, style) - end_of("", style);
    for style in [PictureStyle::Roomy, PictureStyle::Standard, PictureStyle::Compact] {
        assert_eq!(room("hash42", style), 6 * CELL, "{style:?}");
    }
    let call = "a.b(c, d);";
    assert_eq!(room(call, PictureStyle::Roomy), room(call, PictureStyle::Standard));
    assert_eq!(room("a b", PictureStyle::Compact), 2 * CELL + NARROW_BLANK);
    for mark in ".,:;!|)]}`'\"".chars() {
        assert!(room(&mark.to_string(), PictureStyle::Compact) < CELL, "{mark}");
    }

    let code = "    let range_text = &before_text[range_start..line_offsets[hunk.end]];\n".repeat(300);
    let height = |style| {
        let pages = draw(&code, Reader::new("claude-opus-5-6", Some(style))).unwrap().pages;
        assert!(pages.iter().all(|page| pixels(page).1 <= 728), "{style:?}");
        pages.iter().map(|page| pixels(page).1).sum::<usize>()
    };
    let [roomy, standard, compact] = [PictureStyle::Roomy, PictureStyle::Standard, PictureStyle::Compact].map(height);
    assert!(compact < standard && standard < roomy, "{compact} {standard} {roomy}");
}

#[test]
fn a_long_run_of_blanks_takes_the_place_of_its_length() {
    let end = |line: &str| end_of(line, PictureStyle::Standard);
    assert_eq!(["a  b", "a   b", "a            b"].map(|line| (end(line) - MARGIN) / CELL - 1), [4, 3, 4]);
    assert_eq!(end("a   7"), end("a   b") + GAP, "beside it, the length would look like a part of the 7");
    let rule = "stands for that many spaces";
    let code = "if a {\n            b();\n}\n".repeat(200);
    assert!(draw(&code, CLAUDE).unwrap().legend().contains(rule));
    let flat = "let range = before[start..end]; // the hunk\n".repeat(200);
    assert!(!draw(&flat, CLAUDE).unwrap().legend().contains(rule));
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
    let page = |billing: Billing| billing.page(728).ceil();
    assert_eq!([Billing::Claude, Billing::Gpt, Billing::Gemini].map(page), [1456.0, 1353.0, 1120.0]);

    let drawn =
        |text: &str| ["claude", "gpt", "gemini", "qwen"].map(|model| draw(text, Reader::new(model, None)).is_some());
    let code = "    let range_text = &before_text[range_start..line_offsets[hunk.end]];\n";
    assert_eq!(drawn(&code.repeat(60)), [true, true, false, false], "a short page costs Gemini as much as a full one");
    assert_eq!(drawn(&code.repeat(300)), [true, true, true, false]);
    assert_eq!(drawn(&"把大段文字画成图片可以省下很多输入。".repeat(900)), [true; 4]);
}

#[test]
fn every_common_character_has_a_glyph() {
    for c in "azAZ09~|\u{b6}→─├│…“”，。；：（）！？、《》中文繁體鍵盤かな‹›".chars()
    {
        assert!(GLYPHS.places.contains_key(&(c, false)), "{c}");
    }
    assert!("‹›0123456789".chars().all(|c| GLYPHS.places.contains_key(&(c, true))));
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
