//! What a session can do with a child while it works: give it a message, or stop it.

use super::message::{deliver, Outcome};
use super::wait::{child_names, find_child};
use super::*;
use crate::runtime_bridge::tool_dispatch::card_output;

/// A child reads input between two steps, and a step can take as long as a build. `send` answers "queued" after this
/// time, and a notice follows if the child never read the message.
pub(in crate::runtime_bridge) const SEND_ANSWER_AFTER: Duration = Duration::from_secs(20);
const STOP_ANSWER_AFTER_MS: u64 = 30_000;
const NO_CHILDREN: &str = "This session cannot have subagents";
const UNKNOWN_ACTION: &str =
    "INVALID_ARGUMENT: subagent 'action' must be list, wait, send or stop (omit to dispatch or resume)";
pub(in crate::runtime_bridge) const FROM_PARENT: &str = "[Message from the session that dispatched you, sent while you work. Take it into account and go on with your task, unless it says otherwise.]";

fn message_text(input: &Value) -> Option<&str> {
    input["task"].as_str().or(input["brief"].as_str())
}

/// The children in an answer, for the card of the call: who, in which state, and why.
fn card_children(answer: &Value) -> Value {
    let list = |key: &str| answer[key].as_array().cloned().unwrap_or_default();
    let mut children = Vec::new();
    for item in list("items") {
        let state = item.get("state").unwrap_or(&item["status"]);
        let note = item.get("note").unwrap_or(&item["failure_reason"]);
        children.push(json!({"name":item["name"], "child_id":item["child_id"], "state":state, "note":note}));
    }
    children.extend(list("not_running").iter().map(|name| json!({"name":name, "state":"not_running"})));
    json!(children)
}

/// What became of a call that names an action.
pub(super) enum Acted {
    Answer(ToolExecResult),
    /// See `Sent::Resume`.
    Resume(Value),
}

pub(super) enum Sent {
    Answer(Value),
    /// The only child that was named has ended: the message is the task of its next run.
    Resume(Value),
}

/// A message on its way to a child. A hot switch waits for it: the input queue of a child stays behind.
struct OnTheWay(Arc<ProviderRegistry>, String);

impl OnTheWay {
    fn new(registry: &Arc<ProviderRegistry>, child: &str) -> Self {
        registry.child_messages.lock().expect("child messages").push(child.to_owned());
        Self(Arc::clone(registry), child.to_owned())
    }
}

impl Drop for OnTheWay {
    fn drop(&mut self) {
        let mut waiting = self.0.child_messages.lock().expect("child messages");
        if let Some(index) = waiting.iter().position(|child| *child == self.1) {
            waiting.swap_remove(index);
        }
    }
}

/// One message of a session to one of its children.
struct Message {
    id: String,
    /// The tool call that sends it.
    call: String,
    parent: String,
    origin_run: Option<String>,
    child: String,
    name: String,
    provider: String,
    text: String,
}

impl Message {
    fn receipt(&self, state: &str, note: Option<&str>) -> Value {
        let mut receipt = json!({"name":self.name, "child_id":self.child, "state":state});
        if let Some(note) = note {
            receipt["note"] = json!(note);
        }
        receipt
    }

    fn answer(&self, outcome: &Outcome) -> Value {
        match outcome {
            Outcome::Told => self.receipt("delivered", None),
            Outcome::Ended => self.receipt(
                "ended",
                Some("The child ended before it read the message. Read its result, then resume it with the message if that still matters."),
            ),
            Outcome::Failed(reason) => self.receipt("failed", Some(reason)),
        }
    }

    /// Shows the message in both sessions, with what became of it.
    fn record(&self, dispatcher: &Dispatcher, outcome: &Outcome) {
        let (state, reason) = match outcome {
            Outcome::Told => ("delivered", None),
            Outcome::Ended => ("ended", None),
            Outcome::Failed(reason) => ("failed", Some(reason)),
        };
        let event = json!({
            "message_id": self.id,
            "call_id": self.call,
            "child_id": self.child,
            "child_name": self.name,
            "direction": "to_child",
            "text": self.text,
            "state": state,
            "reason": reason,
        });
        for session in [&self.parent, &self.child] {
            observe_event(dispatcher, session, "subagent.message", None, event.clone(), None, auth::now_ms());
        }
    }

    /// Tells the session in a turn of its own that the child never read a message it believes to be queued.
    fn report_unread(&self, store: &Store, registry: &ProviderRegistry, outcome: &Outcome) {
        let why = match outcome {
            Outcome::Told => return,
            Outcome::Ended => "它先结束了",
            Outcome::Failed(reason) => reason,
        };
        let payload = json!({
            "version": 1,
            "job_id": self.id,
            "job_kind": "subagent_message",
            "status": "not_delivered",
            "origin_run_id": self.origin_run,
            "summary": format!("子代理 {} 没有收到你的插话：{why}。原文见 result，需要时用 send 重发。", self.name),
            "name": self.name,
            "child_id": self.child,
            "output": self.text,
        });
        let id = format!("notif-{}", self.id);
        let kind = harness_store::job_notifications::SUBAGENT_MESSAGE_KIND;
        match store.enqueue_job_notification(&id, &self.parent, kind, &payload.to_string(), auth::now_ms()) {
            Ok(_) => registry.bridge_mcp().wake_jobs(&self.parent),
            Err(error) => eprintln!("could not report an unread message to subagent {}: {error}", self.child),
        }
    }
}

impl SessionToolRunner {
    /// Runs a call that names an action. Such a call has a card like any other tool; a dispatch is shown by the events
    /// of its child instead.
    pub(super) async fn act_on_children(
        &self,
        call: &CallId,
        input: &Value,
        cancel: &CancellationToken,
        origin: Option<&RunId>,
    ) -> Acted {
        let effect = self.effect_class("subagent", input);
        // Off the runtime worker: a card is written to the database, whose only writer may be busy.
        let card = |state: &'static str, details: Value| {
            let (runner, call) = (self.clone(), call.clone());
            off_worker(move || runner.tool_card(&call, "subagent", effect, state, details))
        };
        let started = auth::now_ms();
        let arguments = json!({"action":input["action"], "names":child_names(input).unwrap_or_default(), "text":message_text(input)});
        let shown = json!({"rationale":input["rationale"].as_str(), "started_at_ms":started, "arguments":arguments});
        card("running", shown).await;
        let answer = match input["action"].as_str() {
            Some("list" | "wait") => self.child_results(input, cancel, None).await,
            Some("stop") => self.stop_children(input, cancel).await,
            Some("send") => match self.send_to_children(input, call, origin).await {
                Ok(Sent::Answer(answer)) => Ok((answer, 0)),
                // The dispatch goes on with the card.
                Ok(Sent::Resume(dispatch)) => return Acted::Resume(dispatch),
                Err(error) => Err(error),
            },
            _ => Err(UNKNOWN_ACTION.into()),
        };
        // A list names every child the session ever had, and the page has a list of its own.
        let children =
            answer.as_ref().ok().filter(|_| input["action"] != "list").map(|(answer, _)| card_children(answer));
        let result = answered(answer);
        let (output, cut) = card_output(&result.output);
        let mut details = json!({"duration_ms":auth::now_ms() - started, "output":output, "output_truncated":cut, "children":children});
        if result.is_error {
            details["error"] = json!(output);
        }
        card(if result.is_error { "failed" } else { "completed" }, details).await;
        Acted::Answer(result)
    }

    /// The children that `names` of the input means.
    async fn named_children(
        &self,
        input: &Value,
        registry: &Arc<ProviderRegistry>,
    ) -> std::result::Result<Vec<Value>, String> {
        let names = child_names(input)?;
        if names.is_empty() {
            return Err("INVALID_ARGUMENT: send and stop need the names or IDs of the children in 'names'".into());
        }
        let (store, runs, parent) = (self.store.clone(), Arc::clone(registry), self.session_id.clone());
        let children = off_worker(move || sessions::list_subagents(&store, Some(&runs), &parent, None))
            .await
            .map_err(|error| error.to_string())?;
        let mut named: Vec<Value> = Vec::new();
        for name in &names {
            let child = find_child(&children, name)?;
            if !named.iter().any(|known| known["child_id"] == child["child_id"]) {
                named.push(child.clone());
            }
        }
        Ok(named)
    }

    /// Stops the named children, waits for their last words and returns them like `wait`.
    pub(super) async fn stop_children(
        &self,
        input: &Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<(Value, usize), String> {
        let registry = self.child_registry().ok_or(NO_CHILDREN)?;
        let children = self.named_children(input, &registry).await?;
        let (store, dispatcher, parent) = (self.store.clone(), self.dispatcher.clone(), self.session_id.clone());
        let (running, idle) = off_worker(move || {
            let (mut running, mut idle) = (Vec::new(), Vec::new());
            for child in children {
                let id = child["child_id"].as_str().unwrap_or_default();
                let requested = subagent_background::request_stop(&registry, &store, &dispatcher, &parent, id)?;
                if child["status"] == "running" {
                    running.push(child["child_id"].clone());
                } else if !requested {
                    idle.push(child["name"].clone());
                }
            }
            Ok::<_, Error>((running, idle))
        })
        .await
        .map_err(|error| error.to_string())?;
        let (mut answer, changes) = if running.is_empty() {
            (json!({"items":[], "timed_out":false}), 0)
        } else {
            let wait = json!({"action":"wait", "names":running, "mode":"all", "timeout_ms":STOP_ANSWER_AFTER_MS});
            self.child_results(&wait, cancel, None).await?
        };
        answer["not_running"] = json!(idle);
        Ok((answer, changes))
    }

    /// Gives a message to the named children, as an input of their own at the next step.
    pub(super) async fn send_to_children(
        &self,
        input: &Value,
        call: &CallId,
        origin: Option<&RunId>,
    ) -> std::result::Result<Sent, String> {
        let text = message_text(input).map(str::trim).filter(|text| !text.is_empty());
        let text = text.ok_or("INVALID_ARGUMENT: send needs the message in 'task'")?;
        let registry = self.child_registry().ok_or(NO_CHILDREN)?;
        let children = self.named_children(input, &registry).await?;
        if let [child] = &children[..] {
            if child["status"] != "running" {
                let resume = json!({"resume":child["child_id"], "task":text, "rationale":input["rationale"]});
                return Ok(Sent::Resume(resume));
            }
        }
        let sends = children.iter().map(|child| async {
            let field = |key: &str| child[key].as_str().unwrap_or_default().to_owned();
            let unique = auth::random_secret().unwrap_or_else(|_| auth::now_ms().to_string());
            let message = Message {
                id: format!("msg-{unique}"),
                call: call.to_string(),
                parent: self.session_id.clone(),
                origin_run: origin.map(ToString::to_string),
                child: field("child_id"),
                name: field("name"),
                provider: field("provider"),
                text: text.to_owned(),
            };
            if child["status"] == "running" {
                self.send_to(&registry, message).await
            } else {
                message.receipt("ended", Some("The child has ended. Resume it by name to give it the message."))
            }
        });
        Ok(Sent::Answer(json!({"items":futures_util::future::join_all(sends).await})))
    }

    /// The delivery goes on without its caller: a stopped turn does not take back a message that a child may have read.
    async fn send_to(&self, registry: &Arc<ProviderRegistry>, message: Message) -> Value {
        let on_the_way = OnTheWay::new(registry, &message.child);
        let queued = message.receipt(
            "queued",
            Some("The child is in the middle of a step and reads the message after it. You get a notice if it never does."),
        );
        let lost = message.receipt("failed", Some("The delivery broke off."));
        let (store, dispatcher) = (self.store.clone(), self.dispatcher.clone());
        let (reply, mut answer) = oneshot::channel();
        tokio::spawn(async move {
            let text = format!("{FROM_PARENT}\n\n{}", message.text);
            let outcome = deliver(&on_the_way.0, &message.child, &message.provider, text).await;
            // Off the runtime worker: both write to the database.
            off_worker(move || {
                message.record(&dispatcher, &outcome);
                if reply.send(message.answer(&outcome)).is_err() {
                    message.report_unread(&store, &on_the_way.0, &outcome);
                }
            })
            .await;
        });
        match tokio::time::timeout(SEND_ANSWER_AFTER, &mut answer).await {
            Ok(receipt) => receipt.unwrap_or(lost),
            Err(_) => {
                // From here on the task reports a failure by itself; an answer of this very moment still counts.
                answer.close();
                answer.try_recv().unwrap_or(queued)
            }
        }
    }
}
