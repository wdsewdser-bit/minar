//! The news of an Ultra team for a program that reads its prompt only once: what comes later goes out with the results of
//! its tool calls. The cursor of the session moves when the model has read them.

use harness_store::{team, Store};
use std::sync::Mutex;

/// The news of one step. Of a step that is cut off only what its model has read is confirmed; the next step gets the
/// rest again.
pub(crate) struct TeamNews {
    store: Store,
    session: String,
    delivery: Mutex<Delivery>,
}

struct Delivery {
    /// How many requests of the model have ended.
    requests: u64,
    /// The newest update that was handed out.
    handed: i64,
    /// Updates on their way to the model, each with the request whose end shows that they were read.
    unread: Vec<(u64, i64)>,
}

impl TeamNews {
    /// `in_prompt` is the newest update that the prompt of the step has.
    pub(crate) fn new(store: Store, session: String, in_prompt: Option<i64>) -> Self {
        let unread = in_prompt.map(|through| (1, through)).into_iter().collect();
        let delivery = Delivery { requests: 0, handed: in_prompt.unwrap_or(0), unread };
        Self { store, session, delivery: Mutex::new(delivery) }
    }

    /// The next updates, for the result of a tool call. Parallel calls do not get the same ones.
    pub(crate) fn next(&self) -> Option<String> {
        let mut delivery = self.delivery.lock().expect("team news");
        let offer = self.store.read_with(|db| team::offer_after(db, &self.session, delivery.handed));
        let offer = offer.unwrap_or_else(|error| {
            eprintln!("the news of the team of {} could not be read: {error}", self.session);
            None
        })?;
        delivery.handed = offer.through;
        // The end of the request that made this call may not be known here yet. The one after it reads the result.
        let read_by = delivery.requests + 2;
        delivery.unread.push((read_by, offer.through));
        Some(offer.text)
    }

    /// A request of the model has ended, or its whole answer with `last`: the last request has read every result.
    pub(crate) async fn request_ended(&self, last: bool) {
        let read = {
            let mut delivery = self.delivery.lock().expect("team news");
            delivery.requests += 1;
            let ended = if last { u64::MAX } else { delivery.requests };
            let read = delivery.unread.iter().filter(|(by, _)| *by <= ended).map(|(_, through)| *through).max();
            delivery.unread.retain(|(by, _)| *by > ended);
            read
        };
        let Some(through) = read else { return };
        let session = self.session.clone();
        let advanced = crate::runtime_bridge::persistence::write_in_order(&self.store, move |tx| {
            team::advance(tx, &session, through)
        })
        .await;
        if let Err(error) = advanced {
            // The answer is still good. At worst the team repeats itself.
            eprintln!("the news of the team of {} were read, but that was not saved: {error}", self.session);
        }
    }
}
