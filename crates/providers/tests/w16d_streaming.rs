//! Claude 增量文本与最终快照去重 / Claude partial-text and final-snapshot deduplication.
use harness_providers::claude_bridge::ClaudeStreamParser;
use harness_types::{BackendEvent,ModelEvent};
use serde_json::json;
#[test]
fn partial_text_arrives_before_completion_without_duplicate_final_text(){
 let mut parser=ClaudeStreamParser::new();
 let frame=|event|json!({"type":"event","event":"stream_message","data":{"type":"stream_event","event":event}});
 parser.feed_value(&frame(json!({"type":"message_start"})));
 let first=parser.feed_value(&frame(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你"}})));
 assert!(matches!(&first[0],Ok(BackendEvent::Model(ModelEvent::TextDelta{text})) if text=="你"));
 let second=parser.feed_value(&frame(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"好"}})));
 assert!(matches!(&second[0],Ok(BackendEvent::Model(ModelEvent::TextDelta{text})) if text=="好"));
 let full=parser.feed_value(&json!({"type":"event","event":"stream_message","data":{"type":"assistant","session_id":"fixture","uuid":"safe","message":{"content":[{"type":"text","text":"你好"}]}}}));
 assert!(!full.iter().any(|e|matches!(e,Ok(BackendEvent::Model(ModelEvent::TextDelta{..})))));
 parser.feed_value(&frame(json!({"type":"message_start"})));
 let next=parser.feed_value(&json!({"type":"event","event":"stream_message","data":{"type":"assistant","uuid":"next","message":{"content":[{"type":"text","text":"new message"}]}}}));
 assert!(next.iter().any(|e|matches!(e,Ok(BackendEvent::Model(ModelEvent::TextDelta{text})) if text=="new message")));
}
