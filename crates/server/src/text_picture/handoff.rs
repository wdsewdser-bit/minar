//! A render plan recorded at trusted handoff assembly. Never parse section markers out of model/user text.
//! The canonical full HarnessNote stays in history. Only the outbound picture-capable request may use this plan.

use harness_store::{meta, Store};
use serde::{Deserialize, Serialize};

use super::{Billing, Reader};

const LABEL: &str = "Historical archive in the pictures, for reference only. Never replay old tool actions. For exact values use ledger_read(task_id or experience) or history(action:read, seq) before acting.";
const MAX_PLANS: usize = 4;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Plan {
    hash: String,
    pub(crate) reader: Reader,
    pub(crate) core: String,
    pub(crate) archive: String,
}

impl Plan {
    pub(crate) fn new(original: &str, core: String, archive: String, reader: Reader) -> Option<Self> {
        (!archive.is_empty() && core.len() < original.len()).then(|| Self {
            hash: hash(original),
            core,
            archive,
            reader,
        })
    }

    pub(crate) fn compatible_model(&self, model: &str) -> bool {
        self.reader.billing != Billing::Unknown && self.reader.billing == Billing::of(model)
    }

    pub(crate) fn matches(&self, original: &str) -> bool {
        self.hash == hash(original)
    }

    pub(crate) fn prompt(&self, legend: &str) -> String {
        format!("{}\n\n{LABEL} {legend}", self.core)
    }

    /// Also charge the exact index, guard clauses, labels and legend, not just the pictures.
    pub(crate) fn cheaper(
        &self,
        original: &str,
        reader: Reader,
        prompt: &str,
        images: impl Iterator<Item = (u32, u32)>,
    ) -> bool {
        let billing = reader.billing;
        if !matches!(billing, Billing::Claude | Billing::Gpt | Billing::Gemini) {
            return false;
        }
        let image_cost: f64 = images
            .map(|(w, h)| {
                let sq = billing.square() as u32;
                let area = w.div_ceil(sq) as f64 * h.div_ceil(sq) as f64;
                match billing {
                    Billing::Gpt => area * 1.2,
                    Billing::Claude => area,
                    Billing::Gemini => 1120.0,
                    Billing::Unknown => unreachable!(),
                }
            })
            .sum();
        // Reserve a small margin for image/message framing and estimation error.
        billing.text(prompt) + image_cost + 32.0 < billing.text(original) * 0.95
    }

    /// Bounded per-session cache of plans. Losing it never loses canonical history.
    pub(crate) fn remember(self, store: &Store, session: &str) {
        let key = key(session);
        if let Err(error) = store.write_with(move |tx, _| {
            let mut plans: Vec<Plan> = meta::get(tx, &key)?.unwrap_or_default();
            plans.retain(|plan| plan.hash != self.hash);
            plans.push(self);
            if plans.len() > MAX_PLANS {
                plans.drain(..plans.len() - MAX_PLANS);
            }
            meta::set(tx, &key, &plans)
        }) {
            eprintln!("handoff picture plan unavailable: {error}");
        }
    }

    pub(crate) fn load(store: &Store, session: &str) -> Vec<Self> {
        store.read_with(|db| meta::get::<Vec<Plan>>(db, &key(session))).ok().flatten().unwrap_or_default()
    }
}

/// A Claude SDK window owns its prompt outside the actor. Keep its exact-lookup ability until
/// the next SDK handoff actually commits, even if the user has meanwhile switched the option off.
pub(crate) fn sdk_active(store: &Store, session: &str) -> bool {
    store.read_with(|db| meta::get::<bool>(db, &sdk_key(session))).ok().flatten().unwrap_or(false)
}

pub(crate) fn note_sdk_commit(store: &Store, session: &str, active: bool) {
    let key = sdk_key(session);
    if let Err(error) =
        store.write_with(
            move |tx, _| {
                if active {
                    meta::set(tx, &key, &true)
                } else {
                    meta::delete(tx, &key).map(|_| ())
                }
            },
        )
    {
        eprintln!("remembering SDK handoff picture lookup: {error}");
    }
}

fn sdk_key(session: &str) -> String {
    format!("sdk_handoff_picture_active:{session}")
}

fn key(session: &str) -> String {
    format!("handoff_picture_plans:{session}")
}
fn hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

pub(crate) fn dimensions(png: &[u8]) -> (u32, u32) {
    let side = |at| u32::from_be_bytes(png[at..at + 4].try_into().expect("PNG header"));
    (side(16), side(20))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_counts_exact_text_and_requires_actual_savings() {
        let original = "A long archival paragraph and code.\n".repeat(1500);
        let reader = Reader::new("gpt-6.3-astra", None);
        let plan = Plan::new(&original, "core".into(), original.clone(), reader).unwrap();
        assert!(plan.matches(&original));
        assert!(!plan.matches("unrelated"));
        assert!(plan.cheaper(&original, reader, &plan.prompt("legend"), [(640, 640)].into_iter()));
        assert!(!plan.cheaper(&original, reader, &original, [(640, 640)].into_iter()));
        assert!(!plan.cheaper(&original, Reader::new("unknown", None), "core", [(640, 640)].into_iter()));
    }
}
