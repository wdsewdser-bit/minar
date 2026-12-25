//! Actor-owned delivery of ordinary inputs at an already selected API step.
use std::sync::{Arc, Mutex};

use harness_store::{Store, StoreError};
use harness_types::{InputId, Message, MessageId, NoteTag, PersistentEvent, ProviderError, RunId, SessionId, StepId};

use crate::actor::{InputDisposition, QueuedTurn};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchPhase {
    Claim,
    Commit,
    Uncertain,
}

pub(crate) type Committed = (Vec<Message>, Vec<PersistentEvent>, u64, Vec<NoteTag>);

/// The inputs stay here until it is known what became of them.
pub(crate) enum DispatchState {
    Prepared(Vec<QueuedTurn>),
    Dispatching(Vec<QueuedTurn>),
    Delivered(Committed),
}

/// The wire adapter calls begin *after* encoding and *before* commencing the
/// provider request. An ambiguous attempt is never automatically sent again.
pub struct StepDispatch {
    pub(crate) state: Mutex<DispatchState>,
    pub(crate) store: Arc<Store>,
    pub(crate) session: SessionId,
    pub(crate) run: RunId,
    pub(crate) step: StepId,
    pub(crate) records: Vec<(InputId, MessageId)>,
    pub(crate) segment: Vec<Message>,
    pub(crate) extracted_notes: Vec<NoteTag>,
}

impl StepDispatch {
    fn persist(&self, phase: DispatchPhase) -> Result<Committed, StoreError> {
        crate::rewind::persist_input_dispatch(
            &self.store,
            self.session.clone(),
            self.run.clone(),
            if phase == DispatchPhase::Uncertain { Vec::new() } else { self.segment.clone() },
            self.records.clone(),
            self.step.clone(),
            phase,
            if phase == DispatchPhase::Commit { self.extracted_notes.clone() } else { Vec::new() },
        )
    }

    pub fn begin(&self) -> Result<(), ProviderError> {
        let mut state = self.state.lock().expect("step dispatch state");
        let DispatchState::Prepared(inputs) = &mut *state else {
            return Err(ProviderError::Protocol { message: "duplicate input dispatch".into() });
        };
        self.persist(DispatchPhase::Claim).map_err(persist_error)?;
        *state = DispatchState::Dispatching(std::mem::take(inputs));
        Ok(())
    }

    pub fn remove_planned_messages(&self, messages: &mut Vec<Message>) {
        messages.retain(|message| !self.records.iter().any(|(_, id)| *id == message.id));
    }

    /// The provider took the request. Who waits for the inputs hears it now: the step can last as long as a whole turn
    /// of a command line client.
    pub(crate) fn confirm(&self) -> Result<(), ProviderError> {
        let mut state = self.state.lock().expect("step dispatch state");
        let inputs = match &mut *state {
            DispatchState::Prepared(_) => return Ok(()),
            DispatchState::Dispatching(inputs) => inputs,
            DispatchState::Delivered(_) => {
                return Err(ProviderError::Protocol {
                    message: "adapter did not acknowledge the input dispatch boundary".into(),
                })
            }
        };
        let committed = self.persist(DispatchPhase::Commit).map_err(persist_error)?;
        for input in std::mem::take(inputs) {
            input.settle(InputDisposition::Injected);
        }
        *state = DispatchState::Delivered(committed);
        Ok(())
    }

    pub(crate) fn uncertain(&self) -> Result<Committed, StoreError> {
        self.persist(DispatchPhase::Uncertain)
    }
}

fn persist_error(error: StoreError) -> ProviderError {
    ProviderError::Protocol { message: format!("could not persist input dispatch: {error}") }
}
