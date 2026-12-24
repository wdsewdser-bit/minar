//! Actor-owned delivery of ordinary inputs at an already selected API step.
use std::sync::{Arc, Mutex};

use harness_store::{Store, StoreError};
use harness_types::{InputId, Message, MessageId, NoteTag, PersistentEvent, ProviderError, RunId, SessionId, StepId};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchPhase {
    Claim,
    Commit,
    Uncertain,
}

pub(crate) type Committed = (Vec<Message>, Vec<PersistentEvent>, u64, Vec<NoteTag>);

pub(crate) enum DispatchState {
    Prepared,
    Dispatching,
    Delivered(Committed),
}

/// The wire adapter calls begin *after* encoding and *before* commencing the
/// provider request. An ambiguous attempt is never automatically sent again.
pub struct StepDispatch {
    pub(crate) state: Mutex<DispatchState>,
    pub(crate) store: Option<Arc<Store>>,
    pub(crate) session: SessionId,
    pub(crate) run: RunId,
    pub(crate) step: StepId,
    pub(crate) records: Vec<(InputId, MessageId)>,
    pub(crate) segment: Vec<Message>,
    pub(crate) extracted_notes: Vec<NoteTag>,
}

impl StepDispatch {
    fn persist(&self, phase: DispatchPhase) -> Result<Committed, StoreError> {
        if let Some(store) = &self.store {
            return crate::rewind::persist_input_dispatch(
                store,
                self.session.clone(),
                self.run.clone(),
                if phase == DispatchPhase::Uncertain { Vec::new() } else { self.segment.clone() },
                self.records.clone(),
                self.step.clone(),
                phase,
                if phase == DispatchPhase::Commit { self.extracted_notes.clone() } else { Vec::new() },
            );
        }
        let events = self
            .records
            .iter()
            .map(|(input_id, message_id)| match phase {
                DispatchPhase::Claim => unreachable!("an in-memory attempt has no claim event"),
                DispatchPhase::Commit => PersistentEvent::InputDelivered {
                    input_id: input_id.clone(),
                    run_id: self.run.clone(),
                    effective_at: harness_types::events::EffectiveAt::NextStep,
                    message_id: Some(message_id.clone()),
                    step_id: Some(self.step.clone()),
                    backend_ack_ref: None,
                },
                DispatchPhase::Uncertain => PersistentEvent::InputUncertain {
                    input_id: input_id.clone(),
                    run_id: self.run.clone(),
                    step_id: self.step.clone(),
                },
            })
            .collect();
        let notes = if phase == DispatchPhase::Commit { self.extracted_notes.clone() } else { Vec::new() };
        Ok((self.segment.clone(), events, 0, notes))
    }

    pub fn begin(&self) -> Result<(), ProviderError> {
        let mut state = self.state.lock().expect("step dispatch state");
        if !matches!(*state, DispatchState::Prepared) {
            return Err(ProviderError::Protocol { message: "duplicate input dispatch".into() });
        }
        if self.store.is_some() {
            self.persist(DispatchPhase::Claim).map_err(persist_error)?;
        }
        *state = DispatchState::Dispatching;
        Ok(())
    }

    pub fn remove_planned_messages(&self, messages: &mut Vec<Message>) {
        messages.retain(|message| !self.records.iter().any(|(_, id)| *id == message.id));
    }

    pub(crate) fn confirm(&self) -> Result<(), ProviderError> {
        let mut state = self.state.lock().expect("step dispatch state");
        if matches!(*state, DispatchState::Prepared) {
            return Ok(());
        }
        if !matches!(*state, DispatchState::Dispatching) {
            return Err(ProviderError::Protocol {
                message: "adapter did not acknowledge the input dispatch boundary".into(),
            });
        }
        *state = DispatchState::Delivered(self.persist(DispatchPhase::Commit).map_err(persist_error)?);
        Ok(())
    }

    pub(crate) fn uncertain(&self) -> Result<Committed, StoreError> {
        self.persist(DispatchPhase::Uncertain)
    }
}

fn persist_error(error: StoreError) -> ProviderError {
    ProviderError::Protocol { message: format!("could not persist input dispatch: {error}") }
}
