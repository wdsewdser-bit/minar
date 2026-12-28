//! Large texts as pictures in the requests that this program writes itself. The history keeps the text, so a model or an
//! address that takes no pictures gets it. A request is drawn from its beginning each time, and the same texts give the
//! same bytes, so what the provider holds in its cache stays valid.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use harness_types::{BlobRef, Block, Message, MessageId, PreparedRequest, Provenance, Role, ToolImage};

use super::{split_tower, Billing, Drawn, RESULT_NOTE, WORK_FROM_MEMORY};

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

/// Draws what is worth it: the overview at the start of a window, and the results of tools. `is_exact`: a tool whose
/// results the model needs word for word.
pub(crate) fn draw_texts(
    request: &mut PreparedRequest,
    billing: Billing,
    window: Option<u64>,
    is_exact: fn(&str) -> bool,
) {
    let mut room = Room { pages: max_pages(window), bytes: MAX_BYTES };
    let mut told = HashSet::new();
    let mut new_rules = |sheet: &Sheet| -> Vec<&'static str> {
        sheet.rules.iter().copied().filter(|rule| told.insert(*rule)).collect()
    };

    let overview = draw_overview(request, billing, &mut room, &mut new_rules);

    let mut tools = HashMap::new();
    let mut has_pictures = false;
    for block in request.messages.iter_mut().flat_map(|message| &mut message.blocks) {
        match block {
            Block::ToolUse { call_id, name, .. } => {
                tools.insert(call_id.clone(), name.clone());
            }
            Block::ToolResult { call_id, content, images, is_error: false, .. } => {
                let tool = tools.get(call_id).map_or("", String::as_str);
                if is_exact(tool) {
                    continue;
                }
                if let Some(sheet) = sheet(Kind::Result, content, billing).filter(|sheet| room.take(sheet)) {
                    has_pictures = true;
                    let mut beside = [&[RESULT_NOTE], &new_rules(&sheet)[..]].concat().join(" ") + &sheet.pieces;
                    if !sheet.notes.is_empty() {
                        beside = format!("{beside}\n{}", sheet.notes);
                    }
                    let beside: Arc<str> = beside.into();
                    let page = |(n, page): (usize, &Page)| ToolImage {
                        blob: page.blob.clone(),
                        path: format!("text of {call_id}, page {}", n + 1),
                        width: page.width,
                        height: page.height,
                        drawn: Some(Arc::clone(&beside)),
                    };
                    images.splice(..0, sheet.pages.iter().enumerate().map(page));
                } else if has_pictures && tool == "run_code" {
                    content.push('\n');
                    content.push_str(WORK_FROM_MEMORY);
                }
            }
            _ => {}
        }
    }
    if let Some(overview) = overview {
        request.messages.insert(0, overview);
    }
}

/// The system prompt can hold no pictures, so they become the first message.
fn draw_overview(
    request: &mut PreparedRequest,
    billing: Billing,
    room: &mut Room,
    new_rules: &mut impl FnMut(&Sheet) -> Vec<&'static str>,
) -> Option<Message> {
    let tower = request.system_layers.iter_mut().find(|layer| harness_context::is_tower(layer))?;
    let (kept, rest) = split_tower(tower);
    let sheet = sheet(Kind::Overview, &rest, billing).filter(|sheet| room.take(sheet))?;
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
}

type Key = (Kind, Billing, blake3::Hash);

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

fn sheet(kind: Kind, text: &str, billing: Billing) -> Option<Arc<Sheet>> {
    let key = (kind, billing, blake3::hash(text.as_bytes()));
    if let Some(known) = RECENT.lock().expect("recent pictures").get(&key) {
        return known;
    }
    let drawn = match kind {
        Kind::Result => super::draw_result(text, billing),
        Kind::Overview => super::draw(text, billing).map(|drawn| (drawn, "")),
    };
    let sheet = drawn.map(|(Drawn { rules, pieces, pages }, notes)| {
        let page = |png: Vec<u8>| Page {
            blob: BlobRef::from_bytes(&png, "image/png"),
            width: super::WIDTH as u32,
            // The header of a PNG file.
            height: u32::from_be_bytes(png[20..24].try_into().expect("four bytes")),
            png: Arc::new(png),
        };
        Arc::new(Sheet { rules, pieces, notes: notes.to_owned(), pages: pages.into_iter().map(page).collect() })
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
