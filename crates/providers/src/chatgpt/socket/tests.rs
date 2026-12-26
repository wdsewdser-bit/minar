//! Against a local endpoint that takes requests both ways.

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::*;
use crate::stream::{ClientOptions, ReqwestTransport};
use crate::RequestBody;

/// What the endpoint does with sockets.
#[derive(Clone, Copy, PartialEq)]
enum Endpoint {
    Answers,
    StopsAtTheLimit,
    DoesNotOpen,
    ClosesWhenIdle,
    Refuses,
    StopsHalfway,
    IsSilent,
}

/// What reached the endpoint: `http`, `open`, the text of a request on a socket, `closed`.
type Seen = Arc<Mutex<Vec<String>>>;

struct Fixture {
    transport: SocketTransport,
    url: String,
    seen: Seen,
    quota: Arc<Mutex<Option<HeaderMap>>>,
}

async fn fixture(behavior: Endpoint) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/responses", listener.local_addr().unwrap());
    let (seen, quota) = (Seen::default(), Arc::new(Mutex::new(None)));
    let noted = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((connection, _)) = listener.accept().await {
            tokio::spawn(serve_connection(connection, behavior, Arc::clone(&noted)));
        }
    });
    let client = ClientOptions { loopback: true, ..ClientOptions::new(Duration::from_secs(10)) }.build();
    let mut limits = Limits::default();
    if behavior == Endpoint::IsSilent {
        limits.first_event = Duration::from_millis(200);
    }
    let reported = Arc::clone(&quota);
    let transport = SocketTransport {
        http: Arc::new(ReqwestTransport::with_client(client.clone())),
        client,
        sockets: Arc::new(Sockets { limits, ..Sockets::default() }),
        observer: Arc::new(move |headers| *reported.lock().unwrap() = Some(headers.clone())),
    };
    Fixture { transport, url, seen, quota }
}

async fn serve_connection(mut connection: TcpStream, behavior: Endpoint, seen: Seen) {
    let note = |what: &str| seen.lock().unwrap().push(what.to_owned());
    let mut head = [0; 2048];
    loop {
        let read = connection.peek(&mut head).await.unwrap_or(0);
        if read == 0 {
            return;
        }
        let head = String::from_utf8_lossy(&head[..read]).to_lowercase();
        if head.starts_with("get ") {
            note("open");
            assert!(head.contains("authorization: bearer t") && head.contains("openai-beta: responses_websockets"));
            break;
        }
        let mut request = Vec::new();
        // The body of every request here ends like this.
        while !request.ends_with(b"\"model\":\"m\"}") {
            if connection.read_buf(&mut request).await.unwrap_or(0) == 0 {
                return;
            }
        }
        note("http");
        let answer = "data: {\"type\":\"response.completed\",\"over\":\"http\"}\n\n";
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream";
        let answer = format!("{head}\r\ncontent-length: {}\r\n\r\n{answer}", answer.len());
        connection.write_all(answer.as_bytes()).await.unwrap();
    }
    if behavior == Endpoint::DoesNotOpen {
        let _ = connection.write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n").await;
        return;
    }
    let mut socket = tokio_tungstenite::accept_async(connection).await.unwrap();
    if behavior == Endpoint::ClosesWhenIdle {
        return;
    }
    let window = json!({"used_percent": 42, "window_minutes": 300, "reset_at": 1_900_000_000});
    let quota = json!({"type": "codex.rate_limits", "rate_limits": {"primary": window, "secondary": null},
        "credits": {"has_credits": true, "balance": null}});
    let limit = json!({"type": "usage_limit_reached", "resets_in_seconds": 60});
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else { continue };
        note(&text);
        let created = json!({"type": "response.created"});
        let said = [thought(), text_of_the_endpoint(), call_of_the_endpoint()];
        let mut answer = vec![quota.clone(), created];
        answer.extend(said.map(|item| json!({"type": "response.output_item.done", "item": item})));
        let events = match behavior {
            Endpoint::Refuses => vec![json!({"type": "error", "status": 429, "error": limit})],
            Endpoint::StopsHalfway => answer,
            Endpoint::IsSilent => vec![],
            _ => {
                let id = format!("answer {}", requests(&seen).len());
                let end = if behavior == Endpoint::StopsAtTheLimit { "incomplete" } else { "completed" };
                answer.push(json!({"type": format!("response.{end}"), "over": "socket", "response": {"id": id}}));
                answer
            }
        };
        for event in events {
            socket.send(Message::text(event.to_string())).await.unwrap();
        }
    }
    note("closed");
}

fn thought() -> Value {
    json!({"type": "reasoning", "id": "rs", "summary": [], "encrypted_content": "a thought"})
}

fn text_of_the_endpoint() -> Value {
    let content = json!([{"type": "output_text", "text": "Reading.", "annotations": [], "logprobs": []}]);
    json!({"type": "message", "id": "msg", "status": "completed", "role": "assistant", "phase": "commentary", "content": content})
}

fn call_of_the_endpoint() -> Value {
    let arguments = "{\"path\": \"a\", \"limit\": 3}";
    json!({"type": "function_call", "id": "fc", "status": "completed", "call_id": "c", "name": "read", "arguments": arguments})
}

/// The same answer in the words of the history.
fn answer_in_the_history() -> [Value; 3] {
    let content = json!([{"type": "output_text", "text": "Reading."}]);
    let text = json!({"type": "message", "role": "assistant", "phase": "commentary", "content": content});
    let arguments = "{\"limit\":3,\"path\":\"a\"}";
    [thought(), text, json!({"type": "function_call", "call_id": "c", "name": "read", "arguments": arguments})]
}

fn user(text: &str) -> Value {
    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
}

fn result(text: &str) -> Value {
    json!({"type": "function_call_output", "call_id": "c", "output": text})
}

/// The requests that came over a socket.
fn requests(seen: &Seen) -> Vec<Value> {
    seen.lock().unwrap().iter().filter_map(|text| serde_json::from_str(text).ok()).collect()
}

/// A request on a socket that repeats the whole input.
fn whole(input: &[Value]) -> Value {
    json!({"type": "response.create", "model": "m", "input": input})
}

/// A request on a socket that only says what comes after the answer `id`.
fn after(id: &str, input: &[Value]) -> Value {
    json!({"type": "response.create", "model": "m", "previous_response_id": id, "input": input})
}

impl Fixture {
    async fn start(&self, body: Value, extra: Option<(&str, &str)>) -> Result<HttpSseResponse, HttpTransportError> {
        let headers = [("content-type", "application/json"), ("authorization", "Bearer t"), ("session_id", "s")];
        let headers = headers.into_iter().chain(extra).map(|(name, value)| (name.into(), value.into())).collect();
        let request = HttpRequestSpec { url: self.url.clone(), headers, body: RequestBody::new(&body) };
        self.transport.post_sse(request, CancellationToken::new()).await
    }

    async fn start_with(&self, extra: Option<(&str, &str)>) -> Result<HttpSseResponse, HttpTransportError> {
        self.start(json!({"model": "m", "input": [user("go")]}), extra).await
    }

    /// Which way the answer came.
    async fn went_over(&self) -> String {
        self.way_of(&[user("go")]).await
    }

    async fn way_of(&self, input: &[Value]) -> String {
        self.way_of_body(json!({"model": "m", "input": input})).await
    }

    async fn way_of_body(&self, body: Value) -> String {
        let answer = self.start(body, None).await.unwrap_or_else(|error| panic!("{error:?}"));
        let events: Vec<_> = answer.stream.collect().await;
        let last = events.last().unwrap().as_ref().unwrap();
        let event: Value = serde_json::from_slice(last.strip_prefix(b"data: ").unwrap()).unwrap();
        event["over"].as_str().unwrap().to_owned()
    }

    async fn until(&self, what: &str, holds: impl Fn(&Self) -> bool) {
        let wait = async {
            while !holds(self) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait).await.unwrap_or_else(|_| panic!("never: {what}"));
    }

    fn ready(&self) -> usize {
        self.transport.sockets.pool.lock().unwrap().ready.iter().filter(|socket| socket.usable()).count()
    }

    async fn first_request_and_socket(&self) {
        let ready = self.ready();
        assert_eq!(self.went_over().await, "http");
        self.until("a socket is ready", |it| it.ready() > ready).await;
    }

    fn times(&self, what: &str) -> usize {
        self.seen.lock().unwrap().iter().filter(|seen| *seen == what).count()
    }
}

#[tokio::test]
async fn the_requests_after_the_first_share_a_socket_and_only_say_what_is_new() {
    let it = fixture(Endpoint::Answers).await;
    it.first_request_and_socket().await;
    let mut input = vec![user("go")];
    for step in ["one", "two", "three"] {
        assert_eq!(it.way_of(&input).await, "socket");
        input.extend(answer_in_the_history());
        input.extend([result(step), user("a note")]);
    }
    assert_eq!((it.times("http"), it.times("open")), (1, 1));
    let new = |step| [result(step), user("a note")];
    let expected = [whole(&[user("go")]), after("answer 1", &new("one")), after("answer 2", &new("two"))];
    assert_eq!(requests(&it.seen), expected);
    let quota = it.quota.lock().unwrap().clone().expect("the quota comes over the socket too");
    assert_eq!(quota["x-codex-primary-used-percent"], "42");
    assert_eq!(quota["x-codex-primary-reset-at"], "1900000000");
    assert_eq!(quota["x-codex-credits-has-credits"], "true");
    assert_eq!(quota.len(), 4, "what the event leaves open is no header: {quota:?}");
}

#[tokio::test]
async fn a_request_that_does_not_go_on_from_the_last_answer_is_whole() {
    let it = fixture(Endpoint::Answers).await;
    it.first_request_and_socket().await;
    assert_eq!(it.went_over().await, "socket");
    let [thought, text, call] = answer_in_the_history();
    let next = [user("go"), thought.clone(), text.clone(), call.clone(), result("one")];
    let with = |at: usize, field: &str, value: &str| {
        let mut input = next.to_vec();
        input[at][field] = json!(value);
        json!({"model": "m", "input": input})
    };
    let of = |input: &[&Value]| json!({"model": "m", "input": input});
    for (what, body) in [
        ("nothing is new", of(&[&next[0]])),
        ("nothing is new after the answer", of(&[&next[0], &thought, &text, &call])),
        ("an earlier item is another one", with(0, "role", "developer")),
        ("another thought", with(1, "encrypted_content", "another")),
        ("another text", with(2, "content", "another")),
        ("another call", with(3, "arguments", "{\"path\":\"b\"}")),
        ("the answer is left out", of(&[&next[0], &next[4]])),
        ("a part of the answer is left out", of(&[&next[0], &text, &call, &next[4]])),
        ("there is another field", json!({"effort": "high", "model": "m", "input": next})),
    ] {
        it.way_of_body(body.clone()).await;
        let sent = requests(&it.seen);
        assert!(sent.iter().all(|request| request.get("previous_response_id").is_none()), "{what}: {sent:?}");
    }
    assert_eq!(it.way_of(&next).await, "socket", "all the others have left its socket alone");
    assert_eq!(requests(&it.seen).last().unwrap(), &after("answer 1", &next[4..]));
}

/// Such as a session and its subagents.
#[tokio::test]
async fn conversations_with_the_same_headers_do_not_take_the_socket_of_each_other() {
    let it = fixture(Endpoint::Answers).await;
    let starts = [[user("go")], [user("another task")]];
    for start in &starts {
        it.first_request_and_socket().await;
        assert_eq!(it.way_of(start).await, "socket");
    }
    for (at, start) in starts.iter().enumerate() {
        let next = [start, &answer_in_the_history()[..], &[result("one")]].concat();
        assert_eq!(it.way_of(&next).await, "socket");
        assert_eq!(requests(&it.seen).last().unwrap(), &after(&format!("answer {}", at + 1), &[result("one")]));
    }
    assert_eq!((it.times("http"), it.times("open")), (2, 2));
}

#[tokio::test]
async fn an_answer_that_was_cut_short_is_nothing_to_go_on_from() {
    let it = fixture(Endpoint::StopsAtTheLimit).await;
    it.first_request_and_socket().await;
    assert_eq!(it.went_over().await, "socket");
    let next = [&[user("go")], &answer_in_the_history()[..], &[result("one")]].concat();
    assert_eq!(it.way_of(&next).await, "socket");
    assert_eq!(requests(&it.seen), [whole(&[user("go")]), whole(&next)]);
}

#[test]
fn an_answer_is_known_again_in_the_order_of_the_history() {
    let said = |items: &[Value]| {
        let mut said = Said::default();
        items.iter().all(|item| said.add(item)).then_some(said)
    };
    let [text, call] = [text_of_the_endpoint(), call_of_the_endpoint()];
    let [_, _, same_call] = answer_in_the_history();
    let both = json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Reading.Reading."}]});
    let mut other_call = call.clone();
    other_call["call_id"] = json!("d");
    let answer = said(&[thought(), text.clone(), call.clone(), thought(), text, other_call.clone()]);
    let history = [thought(), thought(), both, same_call, other_call.clone()];
    assert!(answer.is_some() && answer == said(&history));
    assert!(
        said(&[thought(), other_call, call]) != said(&[history[0].clone(), history[3].clone(), history[4].clone()])
    );
    assert!(said(&[user("a note")]).is_none() && said(&[json!({"type": "web_search_call"})]).is_none());
    let program =
        |text: &str| said(&[json!({"type": "custom_tool_call", "call_id": "c", "name": "run_code", "input": text})]);
    assert!(program("// @options: { \"maxChars\": 5 }\na") == program("// @options: {\"maxChars\":5}\na"));
    assert!(program("a").is_some() && program("a") != program("b"));
}

#[test]
fn a_model_with_its_own_limit_leaves_the_shared_one_alone() {
    let window = json!({"used_percent": 90, "window_minutes": 300});
    let event = json!({"metered_limit_name": "codex_other", "rate_limits": {"primary": window}});
    let headers = quota_headers(&event);
    assert_eq!(headers["x-codex-other-primary-used-percent"], "90");
    assert!(!headers.contains_key("x-codex-primary-used-percent"), "{headers:?}");
}

#[tokio::test]
async fn a_request_with_another_login_does_not_take_the_socket() {
    let it = fixture(Endpoint::Answers).await;
    it.first_request_and_socket().await;
    drop(it.start_with(Some(("chatgpt-account-id", "other"))).await.unwrap());
    assert_eq!((it.times("http"), requests(&it.seen).len()), (2, 0));
}

#[tokio::test]
async fn a_persistent_run_stays_on_http() {
    let it = fixture(Endpoint::Answers).await;
    for _ in 0..2 {
        drop(it.start_with(Some((LITE_HEADER, "true"))).await.unwrap());
    }
    assert_eq!((it.times("http"), it.times("open")), (2, 0));
}

#[tokio::test]
async fn where_sockets_do_not_open_everything_stays_on_http() {
    let it = fixture(Endpoint::DoesNotOpen).await;
    assert_eq!(it.went_over().await, "http");
    it.until("the attempt failed", |it| it.transport.sockets.pool.lock().unwrap().paused_until.is_some()).await;
    for _ in 0..3 {
        assert_eq!(it.went_over().await, "http");
    }
    assert_eq!((it.times("http"), it.times("open")), (4, 1));
}

#[tokio::test]
async fn a_socket_that_the_endpoint_closed_is_forgotten() {
    let it = fixture(Endpoint::ClosesWhenIdle).await;
    for opened in 1..=2 {
        assert_eq!(it.went_over().await, "http");
        it.until("the closed socket is noticed", |it| it.times("open") == opened && it.ready() == 0).await;
    }
}

/// A socket without a network, for tests with a clock of their own: its requests, its task and the endpoint.
async fn in_memory() -> (mpsc::Sender<Request>, JoinHandle<()>, WebSocketStream<DuplexStream>) {
    let (near, far) = tokio::io::duplex(1024);
    let socket = WebSocketStream::from_raw_socket(near, Role::Client, None).await;
    let endpoint = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
    let (requests, asked) = mpsc::channel(1);
    (requests, tokio::spawn(serve(socket, asked, Limits::default().silence)), endpoint)
}

fn answer_of(events: mpsc::Receiver<Event>) -> Answer {
    let (sockets, observer) = (Arc::default(), Arc::new(|_: &HeaderMap| {}));
    Answer { events, first: None, socket: None, exchange: None, sockets, observer, over: false }
}

#[tokio::test(start_paused = true)]
async fn an_idle_socket_lasts_as_long_as_it_is_pinged() {
    let (_requests, served, mut endpoint) = in_memory().await;
    for _ in 0..90 {
        tokio::time::sleep(Duration::from_secs(20)).await;
        endpoint.send(Message::Ping(Bytes::new())).await.unwrap();
        assert!(matches!(endpoint.next().await, Some(Ok(Message::Pong(_)))));
    }
    let last_ping = Instant::now();
    served.await.unwrap();
    assert_eq!(last_ping.elapsed().as_secs(), 60);
}

/// Such as after a change of the network: the connection looks open, and nothing comes through.
#[tokio::test]
async fn a_socket_that_says_nothing_costs_a_moment_and_not_the_request() {
    let it = fixture(Endpoint::IsSilent).await;
    it.first_request_and_socket().await;
    assert_eq!(it.went_over().await, "http");
    assert_eq!(requests(&it.seen).len(), 1);
    it.until("the silent socket is closed", |it| it.times("closed") == 1).await;
}

#[tokio::test]
async fn a_request_that_a_socket_refuses_goes_out_over_http() {
    let it = fixture(Endpoint::Refuses).await;
    it.first_request_and_socket().await;
    assert_eq!(it.went_over().await, "http");
    assert_eq!((it.times("http"), requests(&it.seen).len()), (2, 1));
}

#[tokio::test]
async fn an_answer_that_is_given_up_ends_the_socket() {
    let it = fixture(Endpoint::StopsHalfway).await;
    it.first_request_and_socket().await;
    let mut answer = it.start_with(None).await.unwrap();
    assert!(answer.stream.next().await.unwrap().is_ok());
    assert_eq!(it.times("closed"), 0);
    drop(answer);
    it.until("the socket is closed", |it| it.times("closed") == 1).await;
    assert_eq!(it.ready(), 0);
}

/// A model can think for minutes without a word. Over HTTP bytes come meanwhile, and here pings.
#[tokio::test(start_paused = true)]
async fn an_answer_goes_on_while_the_endpoint_pings() {
    let (requests, _served, mut endpoint) = in_memory().await;
    let (answer, events) = mpsc::channel(4);
    requests.send(Request { text: "{}".into(), answer }).await.ok().unwrap();
    tokio::spawn(async move {
        for _ in 0..15 {
            tokio::time::sleep(Duration::from_secs(20)).await;
            endpoint.send(Message::Ping(Bytes::new())).await.unwrap();
        }
        endpoint.send(Message::text(r#"{"type":"response.completed","response":{"output":[]}}"#)).await.unwrap();
        while endpoint.next().await.is_some() {}
    });
    let decoder = crate::ResponsesStreamDecoder::new("chatgpt".into());
    let events = crate::sse_bytes_to_model_stream(Box::pin(answer_of(events)), decoder, CancellationToken::new());
    let events: Vec<_> = events.collect().await;
    assert!(events.iter().all(Result::is_ok) && !events.is_empty(), "{events:?}");
}

#[tokio::test]
async fn an_answer_that_breaks_off_is_an_error_and_not_an_end() {
    let (answer, events) = mpsc::channel(4);
    answer.send(Event::read(r#"{"type":"response.created"}"#)).await.ok().unwrap();
    drop(answer);
    let events: Vec<_> = answer_of(events).collect().await;
    assert!(matches!(events[..], [Ok(_), Err(ProviderError::Transport { retryable: true, .. })]), "{events:?}");
}
