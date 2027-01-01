//! Large texts as pictures in the requests that this program writes itself. The history keeps the text, so a model or an
//! address that takes no pictures gets it. A request is drawn from its beginning each time, and the same texts give the
//! same bytes, so what the provider holds in its cache stays valid.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use harness_types::{BesidePictures, BlobRef, Block, Message, MessageId, PreparedRequest, Provenance, Role, ToolImage};

use super::{
    split_tower, Drawn, Reader, PRINTED_NOTE, PROGRAM_IN_PICTURES, PROGRAM_NOTE, RESULT_NOTE, WORK_FROM_MEMORY,
};

const OVERVIEW_IN_PICTURES: &str =
    "(The other messages and the summaries are in the pictures of the first message; the #numbers give the order.)";
const OVERVIEW_LABEL: &str =
    "The pictures show the other messages and the summaries of the work so far. For the exact \
    words read the history by its #number.";

/// Anthropic takes 100 pictures with a small window and 600 with a large one, and a request of 32 MB. The user and the
/// tools bring pictures of their own.
fn max_pages(window: Option<u64>) -> usize {
    if window.is_some_and(|tokens| tokens > 200_000) {
        500
    } else {
        80
    }
}
const MAX_BYTES: usize = 16 * 1024 * 1024;

/// Draws what is worth it: the overview at the start of a window, the results of tools and, with `programs`, the programs
/// that the model wrote for them. `is_exact`: a tool whose results the model needs word for word.
pub(crate) fn draw_texts(
    request: &mut PreparedRequest,
    reader: Option<Reader>,
    window: Option<u64>,
    programs: bool,
    handoff: Option<&[super::handoff::Plan]>,
    is_exact: fn(&str) -> bool,
) {
    let mut room = Room { pages: max_pages(window), bytes: MAX_BYTES };
    if let Some(plans) = handoff {
        draw_handoffs(request, plans, &mut room);
    }
    let Some(reader) = reader else { return };
    let mut told = HashSet::new();
    let mut new_rules = |sheet: &Sheet| -> Vec<&'static str> {
        sheet.rules.iter().copied().filter(|rule| told.insert(*rule)).collect()
    };

    let overview = draw_overview(request, reader, &mut room, &mut new_rules);

    // The pictures of a program go with its result, and a result with an error can have none.
    let succeeded: HashSet<_> = request
        .messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            Block::ToolResult { call_id, is_error: false, .. } if programs => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    let mut tools = HashMap::new();
    let mut written = HashMap::new();
    let mut has_pictures = false;
    for Message { blocks, native_items, .. } in &mut request.messages {
        for block in blocks {
            match block {
                Block::ToolUse { call_id, name, input, .. } => {
                    tools.insert(call_id.clone(), name.clone());
                    if name != "run_code" || !succeeded.contains(call_id) {
                        continue;
                    }
                    let Some(code) = input["code"].as_str().map(str::to_owned) else { continue };
                    let Some(program) = sheet(Kind::Program, &code, reader).filter(|sheet| room.take(sheet)) else {
                        continue;
                    };
                    input["code"] = PROGRAM_IN_PICTURES.into();
                    // Gemini gets its own answers back as they came, not as the blocks say.
                    for item in native_items.iter_mut() {
                        if let Some(sent) = item.payload.pointer_mut("/functionCall/args/code") {
                            if sent.as_str() == Some(code.as_str()) {
                                *sent = PROGRAM_IN_PICTURES.into();
                            }
                        }
                    }
                    written.insert(call_id.clone(), program);
                }
                Block::ToolResult { call_id, content, images, is_error: false, .. } => {
                    let tool = tools.get(call_id).map_or("", String::as_str);
                    if is_exact(tool) {
                        continue;
                    }
                    let program = written.remove(call_id);
                    let above = program
                        .as_ref()
                        .map(|sheet| [&[PROGRAM_NOTE], &new_rules(sheet)[..]].concat().join(" ") + &sheet.pieces);
                    let result = sheet(Kind::Result, content, reader).filter(|sheet| room.take(sheet));
                    let beside = result.as_ref().map(|sheet| {
                        let beside = [&[RESULT_NOTE], &new_rules(sheet)[..]].concat().join(" ") + &sheet.pieces;
                        match sheet.notes.as_str() {
                            "" => beside,
                            notes => format!("{beside}\n{notes}"),
                        }
                    });
                    if result.is_some() {
                        has_pictures = true;
                    } else if has_pictures && tool == "run_code" {
                        content.push('\n');
                        content.push_str(WORK_FROM_MEMORY);
                    }
                    has_pictures |= program.is_some();
                    let beside = match (above, beside) {
                        (Some(above), beside) => {
                            format!("{above}\n{PRINTED_NOTE}\n{}", beside.as_deref().unwrap_or(content))
                        }
                        (None, Some(beside)) => beside,
                        (None, None) => continue,
                    };
                    let is_short = result.as_ref().is_some_and(|sheet| sheet.is_short);
                    let below = (is_short && tool == "run_code").then_some(WORK_FROM_MEMORY);
                    let beside = Arc::new(BesidePictures { above: beside, below });
                    let pages = |sheet: &Option<Arc<Sheet>>, what: &str| -> Vec<ToolImage> {
                        let pages = sheet.iter().flat_map(|sheet| &sheet.pages).enumerate();
                        pages
                            .map(|(n, page)| ToolImage {
                                blob: page.blob.clone(),
                                path: format!("{what} of {call_id}, page {}", n + 1),
                                width: page.width,
                                height: page.height,
                                drawn: Some(Arc::clone(&beside)),
                            })
                            .collect()
                    };
                    let drawn = [pages(&program, "program"), pages(&result, "text")].concat();
                    images.splice(..0, drawn);
                }
                _ => {}
            }
        }
    }
    if let Some(overview) = overview {
        request.messages.insert(0, overview);
    }
}

/// Only a trusted synthetic handoff note with matching assembly metadata can be compressed.
/// Ordinary user text, notices and other blocks are untouched. Original history remains outside this wire copy.
fn draw_handoffs(request: &mut PreparedRequest, plans: &[super::handoff::Plan], room: &mut Room) {
    for message in &mut request.messages {
        if message.role != Role::User || message.source != Provenance::CoreSynthetic || !message.native_items.is_empty()
        {
            continue;
        }
        let mut blocks = Vec::new();
        for block in std::mem::take(&mut message.blocks) {
            let converted = match &block {
                Block::HarnessNote { source, text } if source == "context_window" => {
                    plans.iter().find(|plan| plan.matches(text)).and_then(|plan| {
                        let reader = plan.reader;
                        let sheet = sheet(Kind::Overview, &plan.archive, reader)?;
                        let legend = sheet.rules.join(" ") + &sheet.pieces;
                        let prompt = plan.prompt(&legend);
                        if !plan.cheaper(text, reader, &prompt, sheet.pages.iter().map(|p| (p.width, p.height)))
                            || !room.take(&sheet)
                        {
                            return None;
                        }
                        let mut drawn = vec![Block::HarnessNote { source: source.clone(), text: prompt }];
                        drawn.extend(
                            sheet.pages.iter().map(|page| Block::Image { blob: page.blob.clone(), alt_text: None }),
                        );
                        Some(drawn)
                    })
                }
                _ => None,
            };
            if let Some(converted) = converted {
                blocks.extend(converted);
            } else {
                blocks.push(block);
            }
        }
        message.blocks = blocks;
    }
}

/// The system prompt can hold no pictures, so they become the first message.
fn draw_overview(
    request: &mut PreparedRequest,
    reader: Reader,
    room: &mut Room,
    new_rules: &mut impl FnMut(&Sheet) -> Vec<&'static str>,
) -> Option<Message> {
    let tower = request.system_layers.iter_mut().find(|layer| harness_context::is_tower(layer))?;
    let (kept, rest) = split_tower(tower);
    let sheet = sheet(Kind::Overview, &rest, reader).filter(|sheet| room.take(sheet))?;
    *tower = format!("{kept}\n{OVERVIEW_IN_PICTURES}");
    let text = [&[OVERVIEW_LABEL], &new_rules(&sheet)[..]].concat().join(" ") + &sheet.pieces;
    let mut blocks = vec![Block::Text { text }];
    blocks.extend(sheet.pages.iter().map(|page| Block::Image { blob: page.blob.clone(), alt_text: None }));
    Some(Message {
        id: MessageId::new("overview-in-pictures"),
        seq: request.messages.first().map_or(0, |message| message.seq.saturating_sub(1)),
        role: Role::User,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    })
}

/// What a request can still hold. A text for which there is no room stays text, in every later request too.
struct Room {
    pages: usize,
    bytes: usize,
}

impl Room {
    fn take(&mut self, sheet: &Sheet) -> bool {
        let fits = sheet.pages.len() <= self.pages && sheet.bytes() <= self.bytes;
        if fits {
            self.pages -= sheet.pages.len();
            self.bytes -= sheet.bytes();
        }
        fits
    }
}

/// A text that was drawn.
struct Sheet {
    rules: Vec<&'static str>,
    pieces: String,
    /// What the host says about a program.
    notes: String,
    pages: Vec<Page>,
    is_short: bool,
}

struct Page {
    blob: BlobRef,
    width: u32,
    height: u32,
    png: Arc<Vec<u8>>,
}

impl Sheet {
    fn bytes(&self) -> usize {
        self.pages.iter().map(|page| page.png.len()).sum()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Result,
    Overview,
    Program,
}

type Key = (Kind, Reader, blake3::Hash);

/// What was drawn lately, because every request of a window has the texts of the one before. Also a text that stays
/// text is in here.
#[derive(Default)]
struct Recent {
    sheets: HashMap<Key, (u64, Option<Arc<Sheet>>)>,
    /// By the hash of a blob. Two sheets can have the same page.
    pages: HashMap<String, Weak<Vec<u8>>>,
    bytes: usize,
    uses: u64,
}

const RECENT_BYTES: usize = 256 * 1024 * 1024;
const RECENT_TEXTS: usize = 20_000;

static RECENT: LazyLock<Mutex<Recent>> = LazyLock::new(Mutex::default);

impl Recent {
    fn get(&mut self, key: &Key) -> Option<Option<Arc<Sheet>>> {
        self.uses += 1;
        let (used, sheet) = self.sheets.get_mut(key)?;
        *used = self.uses;
        Some(sheet.clone())
    }

    fn keep(&mut self, key: Key, sheet: Option<Arc<Sheet>>) {
        if self.bytes > RECENT_BYTES || self.sheets.len() > RECENT_TEXTS {
            self.forget_older_half();
        }
        if let Some(sheet) = &sheet {
            self.bytes += sheet.bytes();
            self.pages.extend(sheet.pages.iter().map(|page| (page.blob.blake3.clone(), Arc::downgrade(&page.png))));
        }
        if let Some((_, Some(old))) = self.sheets.insert(key, (self.uses, sheet)) {
            self.bytes -= old.bytes();
        }
    }

    fn forget_older_half(&mut self) {
        let mut uses: Vec<u64> = self.sheets.values().map(|(used, _)| *used).collect();
        uses.sort_unstable();
        let middle = uses[uses.len() / 2];
        self.sheets.retain(|_, (used, _)| *used > middle);
        self.pages.retain(|_, png| png.strong_count() > 0);
        self.bytes = self.sheets.values().filter_map(|(_, sheet)| sheet.as_ref()).map(|sheet| sheet.bytes()).sum();
    }
}

fn sheet(kind: Kind, text: &str, reader: Reader) -> Option<Arc<Sheet>> {
    let key = (kind, reader, blake3::hash(text.as_bytes()));
    if let Some(known) = RECENT.lock().expect("recent pictures").get(&key) {
        return known;
    }
    let drawn = match kind {
        Kind::Result => super::draw_result(text, reader),
        Kind::Overview => super::draw(text, reader).map(|drawn| (drawn, "")),
        Kind::Program => super::draw_program(text, reader).map(|drawn| (drawn, "")),
    };
    let sheet = drawn.map(|(Drawn { rules, pieces, pages, is_short }, notes)| {
        let page = |png: Vec<u8>| {
            // The header of a PNG file.
            let side = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().expect("four bytes"));
            Page { blob: BlobRef::from_bytes(&png, "image/png"), width: side(16), height: side(20), png: Arc::new(png) }
        };
        let pages = pages.into_iter().map(page).collect();
        Arc::new(Sheet { rules, pieces, notes: notes.to_owned(), pages, is_short })
    });
    RECENT.lock().expect("recent pictures").keep(key, sheet.clone());
    sheet
}

/// The file of a page that is in a request. No store has it.
pub(crate) fn page(blob: &BlobRef) -> Option<Vec<u8>> {
    let recent = RECENT.lock().expect("recent pictures");
    recent.pages.get(&blob.blake3)?.upgrade().map(|png| png.to_vec())
}

#[cfg(test)]
mod tests;
