//! What a step has to do with the Ultra team of its session: the tools of the team, and what the others left for it.

use super::*;
use crate::bridge_mcp::team::TeamNews;

/// The place of a session in an Ultra team.
#[derive(Clone, Copy)]
pub(super) struct Team {
    pub(super) root: bool,
    pub(super) member: bool,
    /// A member that has members of its own.
    pub(super) lead: bool,
}

impl Team {
    pub(super) fn joined(self) -> bool {
        self.root || self.member
    }
}

impl Step {
    pub(super) fn team(&self) -> Team {
        let child = self.child.as_ref();
        Team {
            root: self.ultra_root,
            member: child.is_some_and(|child| child.team_member),
            lead: child.is_some_and(|child| child.team_lead),
        }
    }

    /// Gives the root and the members of a team its tools, and takes them from everybody else.
    pub(super) fn join_team(&self) {
        let (team, sid, bridge_mcp) = (self.team(), &self.ids.session, &self.plan.bridge_mcp);
        bridge_mcp.update_access(sid, |access| {
            (access.team_root, access.team_child, access.team_lead) = (team.root, team.member, team.lead)
        });
        if team.joined() {
            bridge_mcp.set_team_dispatcher(sid, &self.plan.dispatcher);
        }
    }

    /// For a client that reads its prompt only once and asks for nothing between its tool calls: puts what the others left
    /// into the prompt. What they leave during the step goes out with the results of its calls.
    pub(super) fn team_news(&self, request: &mut PreparedRequest) -> StepResult<Option<Arc<TeamNews>>> {
        let in_prompt = native_api::team_offer(self, request)?.map(|(through, _)| through);
        let store = self.store().filter(|_| self.team().joined());
        Ok(store.map(|store| Arc::new(TeamNews::new(store.clone(), self.ids.session.clone(), in_prompt))))
    }
}

/// Notes which news the model has read: a request that is answered has read its prompt and every result before it.
/// A client can report the usage of one answer several times, but how full the context is only once.
pub(super) fn confirm_news(events: BackendStream, news: Option<Arc<TeamNews>>) -> BackendStream {
    let Some(news) = news else { return events };
    Box::pin(events.then(move |event| {
        let news = Arc::clone(&news);
        async move {
            match &event {
                Ok(BackendEvent::Model(ModelEvent::ContextSnapshot { .. })) => news.request_ended(false).await,
                Ok(BackendEvent::Model(ModelEvent::Finished { finish_reason, .. })) if finish_reason == "stop" => {
                    news.request_ended(true).await;
                }
                _ => {}
            }
            event
        }
    }))
}
