//! What a turn of a bridge sent.

use harness_providers::BackendStream;
use harness_types::{BackendEvent, ModelEvent, ProviderError};

pub type TurnEvent = Result<BackendEvent, ProviderError>;

/// Waits for the end of the turn.
pub async fn collect(mut stream: BackendStream) -> Vec<TurnEvent> {
    let mut events = Vec::new();
    while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        events.push(event);
    }
    events
}

pub fn text(events: &[TurnEvent]) -> String {
    let text = |event: &TurnEvent| match event {
        Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) => Some(text.clone()),
        _ => None,
    };
    events.iter().filter_map(text).collect()
}

pub fn thinking(events: &[TurnEvent]) -> Vec<&str> {
    let thought = |event| match event {
        &Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { ref text })) => Some(text.as_str()),
        _ => None,
    };
    events.iter().filter_map(thought).collect()
}

/// Prints the events when the turn has no regular end.
#[track_caller]
pub fn assert_finished(events: &[TurnEvent]) {
    let finished = |event: &TurnEvent| matches!(event, Ok(BackendEvent::Model(ModelEvent::Finished { .. })));
    assert!(events.iter().any(finished), "the turn did not finish: {events:?}");
}

#[track_caller]
pub fn assert_cancelled(events: &[TurnEvent]) {
    assert!(matches!(events.last(), Some(Err(ProviderError::Cancelled))), "the turn was not cancelled: {events:?}");
}
