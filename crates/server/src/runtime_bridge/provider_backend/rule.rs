//! The rule that the user confirmed for a session, on a channel whose client keeps the conversation. An API request
//! carries the rule every time. Here it goes into the prompt once, and again when it has changed or when the model goes on
//! in a conversation that was not told.

use super::*;
use harness_store::meta;
use serde::{Deserialize, Serialize};

const WITHDRAWN: &str = "[The manager-confirmed session constraint above no longer applies: the user withdrew it.]";

/// The conversation of a client that was told the rule last, and which version of it.
#[derive(Serialize, Deserialize)]
struct Told {
    conversation: String,
    revision: String,
}

fn told_key(session: &str) -> String {
    format!("session_rule:{session}")
}

/// What the prompt of this step says about the rule.
pub(super) struct RuleNews {
    /// Where to note it. None for a child: only the session itself has a rule.
    record: Option<(Store, String)>,
    /// The version in force.
    revision: Option<String>,
    /// The prompt has something that its conversation did not know.
    told: bool,
}

impl Step {
    /// The rule of the session. A child and a fork have none.
    pub(super) fn load_rule(&mut self) -> StepResult<()> {
        let Some(store) = self.store().filter(|_| self.child.is_none()) else { return Ok(()) };
        self.rule = session_constraint::load(store, &self.ids.session, None)
            .map_err(|_| ProviderError::Protocol { message: "Could not load confirmed session constraint".into() })?;
        self.identity.session_constraint_revision = self.rule.as_ref().map(|rule| rule.revision().to_owned());
        Ok(())
    }

    /// Puts the rule in front of the prompt unless the conversation that the client goes on with was told. After a rewind
    /// nobody knows what is left in it.
    pub(super) fn tell_rule(
        &self,
        prompt: &mut String,
        goes_on: Option<String>,
        rewound: bool,
    ) -> StepResult<RuleNews> {
        let session = &self.ids.session;
        let Some(store) = self.store().filter(|_| self.child.is_none()) else {
            return Ok(RuleNews { record: None, revision: None, told: false });
        };
        let told: Option<Told> =
            store.read_with(|c| meta::get(c, &told_key(session))).map_err(checkpoints::store_error)?;
        let known = told.filter(|told| goes_on.as_ref() == Some(&told.conversation)).map(|told| told.revision);
        let news = match (&self.rule, known) {
            (Some(rule), Some(known)) if !rewound && known == rule.revision() => None,
            (Some(rule), _) => Some(rule.text()),
            (None, known) => known.map(|_| WITHDRAWN.to_owned()),
        };
        if let Some(news) = &news {
            *prompt = format!("{news}\n\n{prompt}");
        }
        let revision = self.rule.as_ref().map(|rule| rule.revision().to_owned());
        Ok(RuleNews { record: Some((store.clone(), session.clone())), revision, told: news.is_some() })
    }
}

impl RuleNews {
    /// This conversation holds the prompt now. If the note fails, it is told once more.
    async fn reached(&mut self, conversation: String) {
        self.told = false;
        let Some((store, session)) = &self.record else { return };
        let key = told_key(session);
        let told = self.revision.clone().map(|revision| Told { conversation, revision });
        let noted = persistence::write_in_order(store, move |tx| match &told {
            Some(told) => meta::set(tx, &key, told),
            None => meta::delete(tx, &key).map(|_| ()),
        });
        if let Err(error) = noted.await {
            eprintln!("could not note that the model knows the rule of session {session}: {error}");
        }
    }
}

/// Notes which conversation was told: the one of this step when its model begins to answer, and every window that the
/// bridge opens on the way, because the first message of such a window has the rule in it.
pub(super) fn confirm_rule(
    events: BackendStream,
    news: RuleNews,
    conversation: impl Fn() -> Option<String> + Send + 'static,
) -> BackendStream {
    if news.revision.is_none() && !news.told {
        return events;
    }
    let state = (events, news, conversation);
    Box::pin(futures_util::stream::unfold(state, |(mut events, mut news, conversation)| async move {
        let event = events.next().await?;
        let reached =
            opened_window(&event).or_else(|| (news.told && model_answers(&event)).then(&conversation).flatten());
        if let Some(reached) = reached {
            news.reached(reached).await;
        }
        Some((event, (events, news, conversation)))
    }))
}

fn opened_window(event: &StepResult<BackendEvent>) -> Option<String> {
    match event {
        Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item }))
            if backend_streams::is_claude_item(item, "window_handoff") =>
        {
            item.payload["session_id"].as_str().map(str::to_owned)
        }
        _ => None,
    }
}
