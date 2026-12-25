//! What the model thinks during a turn. Only the transcript that `agy` writes has it.

use std::collections::HashSet;
use std::path::PathBuf;

use harness_types::{BackendEvent, ModelEvent};
use tokio::task::{spawn_blocking, JoinHandle};

use crate::agy_bridge::transcript::{submitted_steps, transcript_file_path, IncrementalTranscriptReader};
use crate::bridge_turn::TurnEvent;
use crate::AgyStreamParser;

/// Follows the transcript during one turn.
pub(super) struct Thinking {
    dir: Option<PathBuf>,
    conversation: String,
    prompt: String,
    /// None while a look is under way, and for good after one was lost.
    reader: Option<IncrementalTranscriptReader>,
    looking: Option<JoinHandle<IncrementalTranscriptReader>>,
    /// How many steps are older than this turn. None when nobody knows: old thinking must not look new.
    older: Option<usize>,
    generation: u64,
    known: usize,
    shown: HashSet<u64>,
}

impl Thinking {
    /// Has to come before the prompt is sent: whatever is there by then is older than the turn.
    pub(super) async fn before_turn(dir: Option<PathBuf>, conversation: String, prompt: String, is_new: bool) -> Self {
        let (mut reader, mut older) = (IncrementalTranscriptReader::new(), None);
        if let Some(dir) = dir.clone() {
            let conversation = conversation.clone();
            let first_look = spawn_blocking(move || {
                let older = reader.turn_start(&dir, &conversation);
                let no_file = || is_new && !transcript_file_path(&dir, &conversation).exists();
                let older = older.or_else(|| no_file().then_some(0));
                (reader, older)
            });
            (reader, older) = first_look.await.unwrap_or_default();
        }
        Self {
            dir,
            conversation,
            prompt,
            generation: reader.generation,
            known: reader.steps.len(),
            reader: Some(reader),
            looking: None,
            older,
            shown: HashSet::new(),
        }
    }

    pub(super) fn can_look(&self) -> bool {
        self.dir.is_some() && self.older.is_some() && self.reader.is_some()
    }

    /// Starts to read what is new, off the async workers.
    pub(super) fn look(&mut self) {
        if let (Some(dir), Some(mut reader)) = (self.dir.clone(), self.reader.take()) {
            let conversation = self.conversation.clone();
            self.looking = Some(spawn_blocking(move || {
                reader.refresh(&dir, &conversation);
                reader
            }));
        }
    }

    /// Waits for the end of the look, forever when there is none. True when the transcript has grown.
    pub(super) async fn looked(&mut self) -> bool {
        let Some(looking) = &mut self.looking else { return std::future::pending().await };
        let reader = looking.await;
        self.looking = None;
        let Ok(reader) = reader else { return false };
        if reader.generation != self.generation {
            // Another file: nobody knows which of its steps are new.
            self.older = None;
        }
        let known = std::mem::replace(&mut self.known, reader.steps.len());
        self.reader = Some(reader);
        self.known > known
    }

    /// The thinking after the prompt that has not been shown yet.
    pub(super) fn new_events(&mut self) -> Vec<TurnEvent> {
        let (Some(older), Some(reader)) = (self.older, &self.reader) else { return Vec::new() };
        let steps = submitted_steps(reader.steps.get(older..).unwrap_or_default(), &self.prompt);
        let mut events = Vec::new();
        for step in steps.iter().skip(1).filter(|step| step["source"] == "MODEL") {
            if let (Some(index), Some(text)) =
                (step["step_index"].as_u64(), AgyStreamParser::extract_step_thinking(step))
            {
                if self.shown.insert(index) {
                    events.push(Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text: text.to_owned() })));
                }
            }
        }
        events
    }

    /// Everything that is still to be shown at the end of the turn.
    pub(super) async fn rest(&mut self) -> Vec<TurnEvent> {
        if self.looking.is_some() {
            self.looked().await;
        }
        if self.can_look() {
            self.look();
            self.looked().await;
        }
        self.new_events()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::Path;

    use serde_json::{json, Value};

    use super::*;
    use crate::temp_dir::TempDir;

    async fn start(dir: &Path, is_new: bool) -> Thinking {
        Thinking::before_turn(Some(dir.to_owned()), "conversation".to_owned(), "question".to_owned(), is_new).await
    }

    fn append(dir: &Path, steps: &[Value]) {
        let path = transcript_file_path(dir, "conversation");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        for step in steps {
            writeln!(file, "{step}").unwrap();
        }
    }

    fn prompt() -> Value {
        json!({"type": "USER_INPUT", "content": "question"})
    }

    fn thought(index: u64, text: &str) -> Value {
        json!({"step_index": index, "type": "PLANNER_RESPONSE", "source": "MODEL", "thinking": text})
    }

    fn texts(events: Vec<TurnEvent>) -> Vec<String> {
        let text = |event| match event {
            Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })) => text,
            other => panic!("not a thought: {other:?}"),
        };
        events.into_iter().map(text).collect()
    }

    #[tokio::test]
    async fn each_thought_is_shown_once() {
        let dir = TempDir::new();
        let mut thinking = start(&dir, true).await;
        append(&dir, &[prompt(), thought(1, "first")]);
        thinking.look();
        assert!(thinking.looked().await, "the transcript has grown");
        assert_eq!(texts(thinking.new_events()), ["first"]);
        thinking.look();
        assert!(!thinking.looked().await);
        assert!(thinking.new_events().is_empty());
        append(&dir, &[thought(2, "second")]);
        assert_eq!(texts(thinking.rest().await), ["second"]);
    }

    #[tokio::test]
    async fn a_look_that_is_under_way_at_the_end_of_the_turn_is_not_lost() {
        let dir = TempDir::new();
        let mut thinking = start(&dir, true).await;
        append(&dir, &[prompt(), thought(1, "last")]);
        thinking.look();
        assert_eq!(texts(thinking.rest().await), ["last"]);
    }

    /// The same question may have been asked before, so its old answer must not be taken for the new one.
    #[tokio::test]
    async fn only_what_comes_after_the_start_of_the_turn_is_new() {
        let old = [prompt(), thought(1, "old")];
        let new = [prompt(), thought(3, "new")];
        // The old steps can be read before the turn starts.
        let dir = TempDir::new();
        append(&dir, &old);
        let mut thinking = start(&dir, false).await;
        append(&dir, &new);
        assert_eq!(texts(thinking.rest().await), ["new"]);
        // The conversation is old, but its transcript only turns up later.
        let dir = TempDir::new();
        let mut thinking = start(&dir, false).await;
        append(&dir, &old);
        append(&dir, &new);
        assert!(!thinking.can_look());
        assert!(thinking.rest().await.is_empty());
    }
}
