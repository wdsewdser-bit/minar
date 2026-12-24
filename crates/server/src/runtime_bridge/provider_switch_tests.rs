//! Switching a live session between API and native backends keeps the conversation.

use super::w11_review_tests::{command, Fixture};
use super::*;
use harness_providers::{ClaudeBridge, ClaudeBridgeConfig};
use std::time::Duration;

/// Records every turn it receives, then answers. Refuses a prompt that contains FAIL_THIS_TURN.
const FAKE_CLAUDE: &str = r#"
import readline from 'node:readline';
import {appendFileSync} from 'node:fs';
const emit=x=>console.log(JSON.stringify(x));
let native='claude-'+process.pid,n=0;
readline.createInterface({input:process.stdin}).on('line',line=>{
 const r=JSON.parse(line),p=r.params??{};
 if(r.op==='initialize'){native=p.session_id??native;emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});return;}
 if(r.op==='send_turn'&&JSON.stringify(p.prompt).includes('FAIL_THIS_TURN')){emit({type:'response',id:r.id,ok:false,error:{code:'BRIDGE_ERROR',message:'fixture refused the turn'}});return;}
 emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
 if(r.op!=='send_turn')return;
 native=p.session_id??native;
 appendFileSync(LOG_PATH,JSON.stringify({native,prompt:p.prompt,system:JSON.stringify(p.system_prompt??null)})+'\n');
 const uuid='anchor-'+(++n);
 emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:native,uuid,message:{content:[{type:'text',text:'CLAUDE_ANSWER'}]}}});
 emit({type:'event',event:'turn_completed',data:{session_id:native,safe_rewind_anchor:uuid,is_error:false}});
 emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#;

struct Switching {
    f: Fixture,
    bridge: Arc<ClaudeBridge>,
    log: PathBuf,
    sid: String,
    sent: usize,
}

impl Switching {
    fn new() -> Self {
        let f = Fixture::new();
        let log = f._dir.path().join("claude-turns.jsonl");
        let script = f._dir.path().join("switch-claude.mjs");
        std::fs::write(&script, FAKE_CLAUDE.replace("LOG_PATH", &json!(log).to_string())).unwrap();
        let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
            bridge_script: Some(script),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        }));
        f.service.registry.set_claude_bridge(bridge.clone());
        f.service.registry.register(ProviderEntry {
            id: "claude".into(),
            kind: "claude-bridge".into(),
            base_url: "cli://fixture".into(),
            models: vec!["sonnet".into(), "opus".into()],
            has_key: true,
            provider: None,
        });
        let sid = f.create();
        Self { f, bridge, log, sid, sent: 0 }
    }

    async fn use_model(&self, model: &str) {
        let id = format!("use-{}-{model}", self.sent);
        self.f
            .service
            .session_update(
                &self.f.admin,
                command(
                    &id,
                    json!({"session_id": self.sid, "expected_seq": self.f.seq(&self.sid),
                    "patch": {"explicit_model": model, "thinking": "low"}}),
                ),
            )
            .await
            .unwrap();
    }

    async fn send(&mut self, service: &Arc<RuntimeService>, text: &str) {
        let finished = self.send_and_wait(service, text).await;
        assert_eq!(finished["status"], "succeeded", "{finished}");
    }

    /// Sends one message and returns the `run.finished` payload of its turn.
    async fn send_and_wait(&mut self, service: &Arc<RuntimeService>, text: &str) -> Value {
        self.sent += 1;
        service
            .turn_send(
                &self.f.admin,
                command(
                    &format!("send-{}", self.sent),
                    json!({"session_id": self.sid, "skip_prefetch": true,
                    "content": [{"type": "text", "text": text}]}),
                ),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            while self.f.events(&self.sid, "run.finished").len() < self.sent {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        self.f.events(&self.sid, "run.finished").pop().unwrap()
    }

    /// One turn answered by the fixture's API provider.
    async fn api_turn(&mut self, text: &str, answer: &str) {
        self.f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: answer.into() }]);
        let service = self.f.service.clone();
        self.send(&service, text).await;
    }

    async fn claude_turn(&mut self, text: &str) -> Value {
        let service = self.f.service.clone();
        self.send(&service, text).await;
        self.last_claude_turn()
    }

    fn last_claude_turn(&self) -> Value {
        let log = std::fs::read_to_string(&self.log).unwrap();
        serde_json::from_str(log.lines().last().unwrap()).unwrap()
    }
}

fn prompt(turn: &Value) -> &str {
    turn["prompt"].as_str().unwrap()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_gets_the_turns_another_backend_answered() {
    let mut s = Switching::new();
    s.api_turn("the codeword is PINEAPPLE", "API_ANSWER_1").await;

    // A new native conversation has seen nothing yet.
    s.use_model("claude/sonnet").await;
    let first = s.claude_turn("first question for claude").await;
    assert!(prompt(&first).contains("User: the codeword is PINEAPPLE"), "{first}");
    assert!(prompt(&first).contains("Assistant: API_ANSWER_1"), "{first}");
    assert!(prompt(&first).ends_with("first question for claude"), "{first}");
    assert!(s.f.events(&s.sid, "provider.warning").iter().any(|w| w["code"] == "MODEL_SWITCH_CONTEXT_REBUILT"));

    // Its own turns are not repeated.
    let second = s.claude_turn("second question for claude").await;
    assert_eq!(second["native"], first["native"]);
    assert!(!prompt(&second).contains("PINEAPPLE"), "{second}");

    // The same Claude model comes back after an API turn: it keeps its conversation and gets only what it missed.
    s.use_model("test/one").await;
    s.api_turn("the codeword is now MANGO", "API_ANSWER_2").await;
    s.use_model("claude/sonnet").await;
    let third = s.claude_turn("third question for claude").await;
    assert_eq!(third["native"], first["native"]);
    assert!(prompt(&third).contains("User: the codeword is now MANGO"), "{third}");
    assert!(prompt(&third).contains("Assistant: API_ANSWER_2"), "{third}");
    assert!(!prompt(&third).contains("PINEAPPLE"), "already in the native conversation: {third}");
    assert!(prompt(&third).ends_with("third question for claude"), "{third}");

    // Nor does a restart make it repeat anything.
    s.bridge.close_session(&s.sid);
    let restarted = s.f.restart();
    s.send(&restarted, "fourth question for claude").await;
    let fourth = s.last_claude_turn();
    assert!(!prompt(&fourth).contains("MANGO"), "{fourth}");
    s.bridge.shutdown(Duration::from_secs(2)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_context_change_does_not_hide_the_turns_after_it() {
    let mut s = Switching::new();
    s.api_turn("the codeword is PINEAPPLE", "API_ANSWER_1").await;
    let checkpoint = s.f.service.session_get(json!({"session_id": s.sid, "include": "tower"})).unwrap()
        ["active_checkpoint_id"]
        .clone();
    s.api_turn("discard this turn", "API_ANSWER_2").await;
    s.f.service
        .session_context_mutate(
            &s.f.admin,
            "session.revert",
            command(
                "revert-before-switch",
                json!({"session_id": s.sid, "expected_seq": s.f.seq(&s.sid),
                "target_checkpoint_id": checkpoint, "mode": "context_only"}),
            ),
        )
        .await
        .unwrap();
    s.api_turn("the codeword is now MANGO", "API_ANSWER_3").await;

    s.use_model("claude/sonnet").await;
    let turn = s.claude_turn("first question for claude").await;
    let everything = turn.to_string();
    assert!(everything.contains("PINEAPPLE"), "{turn}");
    assert!(prompt(&turn).contains("User: the codeword is now MANGO"), "{turn}");
    assert!(prompt(&turn).contains("Assistant: API_ANSWER_3"), "{turn}");
    assert!(!everything.contains("discard this turn"), "{turn}");
    s.bridge.shutdown(Duration::from_secs(2)).await;
}

/// A resumed conversation carries the thinking signatures of the model that wrote it.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_first_turn_after_a_model_switch_does_not_bring_back_the_old_conversation() {
    let mut s = Switching::new();
    s.use_model("claude/sonnet").await;
    let old = s.claude_turn("the codeword is PINEAPPLE").await;

    s.use_model("claude/opus").await;
    let service = s.f.service.clone();
    let failed = s.send_and_wait(&service, "FAIL_THIS_TURN").await;
    assert_eq!(failed["status"], "failed", "{failed}");

    let next = s.claude_turn("second question for claude").await;
    assert_ne!(next["native"], old["native"], "{next}");
    assert!(prompt(&next).contains("User: the codeword is PINEAPPLE"), "{next}");
    s.bridge.shutdown(Duration::from_secs(2)).await;
}
