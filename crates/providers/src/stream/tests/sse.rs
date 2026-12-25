use super::*;

#[test]
fn the_last_event_may_lack_its_blank_line() {
    let mut parser = SseParser::new();
    assert!(parser.push_bytes(b"event: done\ndata: {\"ok\":true}\n").unwrap().is_empty());
    let flushed = parser.finish().unwrap();
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0].event.as_deref(), Some("done"));
    assert_eq!(flushed[0].data, "{\"ok\":true}");

    let mut parser2 = SseParser::new();
    assert!(parser2.push_bytes(b"data: {\"tail\":1}").unwrap().is_empty());
    let flushed2 = parser2.finish().unwrap();
    assert_eq!(flushed2.len(), 1);
    assert_eq!(flushed2[0].data, "{\"tail\":1}");
}
