//! Requests to the subscription over a WebSocket.
//!
//! An HTTP request carries the whole conversation and all tools, which takes about a second on a long line, every time. On
//! a socket the endpoint still knows the last request and its answer, so the next request only says what is new.
//!
//! A request takes a socket that is ready. Without one it goes out over HTTP, and a socket for the next request opens
//! meanwhile: no request waits for one, and where they do not get through, all stays on HTTP.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;
use futures_util::{SinkExt, StreamExt};
use harness_types::{decode_tool_arguments, ProviderError};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{StatusCode, Upgraded};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;

use super::persistent::LITE_HEADER;
use crate::responses::freeform::arguments_of;
use crate::stream::DEFAULT_RESPONSE_HEADER_TIMEOUT;
use crate::{BoxFuture, HttpRequestSpec, HttpSseResponse, HttpTransport, HttpTransportError};

/// Ready sockets of all sessions together.
const KEPT: usize = 16;

type Headers = Vec<(String, String)>;
pub(super) type HeaderObserver = Arc<dyn Fn(&HeaderMap) + Send + Sync>;

#[derive(Clone, Copy)]
struct Limits {
    open: Duration,
    /// The endpoint reports the quota at once. A socket that says nothing for this long broke without a sign of it.
    first_event: Duration,
    /// The endpoint pings an idle socket every 20 seconds. After a minute without one the socket is broken.
    silence: Duration,
    /// The endpoint closes a socket after 60 minutes.
    age: Duration,
    /// Until the next attempt after a socket that did not open.
    pause: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            open: Duration::from_secs(20),
            first_event: Duration::from_secs(20),
            silence: Duration::from_secs(60),
            age: Duration::from_secs(50 * 60),
            pause: Duration::from_secs(5 * 60),
        }
    }
}

/// The sockets that are ready for a request.
#[derive(Default)]
pub(super) struct Sockets {
    pool: Mutex<Pool>,
    limits: Limits,
}

#[derive(Default)]
struct Pool {
    /// The one that was used last is the last one.
    ready: Vec<Socket>,
    opening: Vec<Headers>,
    paused_until: Option<Instant>,
}

/// A socket that no answer uses. Its task ends when this is dropped.
struct Socket {
    /// A socket belongs to a login and to a session, as they stood in the headers when it opened.
    headers: Headers,
    good_until: Instant,
    requests: mpsc::Sender<Request>,
    /// None: there is nothing to go on from.
    last: Option<Exchange>,
}

impl Socket {
    fn usable(&self) -> bool {
        !self.requests.is_closed() && Instant::now() < self.good_until
    }
}

struct Request {
    text: String,
    answer: mpsc::Sender<Event>,
}

/// The body of a request in its parts, each as the text it has there. The same value always has the same text.
struct Body<'a> {
    /// All but the input.
    fields: BTreeMap<&'a str, &'a RawValue>,
    input: Vec<&'a RawValue>,
    told: Told,
}

/// What a request says, in hashes: with pictures its text can have many megabytes.
struct Told {
    fields: blake3::Hash,
    input: Vec<blake3::Hash>,
}

impl<'a> Body<'a> {
    fn read(text: &'a str) -> Option<Self> {
        let mut fields: BTreeMap<&str, &RawValue> = serde_json::from_str(text).ok()?;
        let input: Vec<&RawValue> = serde_json::from_str(fields.remove("input")?.get()).ok()?;
        let told = Told {
            fields: blake3::hash(&serde_json::to_vec(&fields).ok()?),
            input: input.iter().map(|item| blake3::hash(item.get().as_bytes())).collect(),
        };
        Some(Self { fields, input, told })
    }

    /// The message for a socket. `known` is an answer that the endpoint has, and how much of the input it knows with it.
    fn message(&self, known: Option<(&str, usize)>) -> String {
        #[derive(Serialize)]
        struct Create<'a> {
            r#type: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            previous_response_id: Option<&'a str>,
            input: &'a [&'a RawValue],
            #[serde(flatten)]
            fields: &'a BTreeMap<&'a str, &'a RawValue>,
        }
        let (previous_response_id, known) = known.unzip();
        let input = &self.input[known.unwrap_or(0)..];
        let message = Create { r#type: "response.create", previous_response_id, input, fields: &self.fields };
        serde_json::to_string(&message).expect("its parts are JSON already")
    }
}

/// The last request on a socket and what came back.
struct Exchange {
    told: Told,
    said: Said,
    /// The id of the answer.
    id: String,
}

impl Exchange {
    /// How much of the input the endpoint knows after this exchange. None: the request does not go on from here.
    fn covers(&self, body: &Body) -> Option<usize> {
        let told = self.told.input.len();
        if body.told.fields != self.told.fields || !body.told.input.starts_with(&self.told.input) {
            return None;
        }
        let mut said = Said::default();
        let repeats = |item: &&&RawValue| serde_json::from_str(item.get()).is_ok_and(|item| said.add(&item));
        let known = told + body.input[told..].iter().take_while(repeats).count();
        (said == self.said && known < body.input.len()).then_some(known)
    }
}

/// What an answer says. The history writes its thoughts first, then all of its text as one, then the calls with their
/// arguments written anew, so each kind is compared on its own.
#[derive(Default, PartialEq)]
struct Said {
    thoughts: Vec<String>,
    text: String,
    /// Id, name and arguments.
    calls: Vec<(String, String, Value)>,
}

impl Said {
    /// False: the item is nothing that a model says and the history repeats.
    fn add(&mut self, item: &Value) -> bool {
        let text = |field: &str| item[field].as_str().unwrap_or_default().to_owned();
        match item["type"].as_str() {
            Some("reasoning") => self.thoughts.push(text("encrypted_content")),
            Some("message") if item["role"] == "assistant" => {
                let parts = item["content"].as_array().into_iter().flatten();
                self.text.extend(parts.filter_map(|part| part["text"].as_str().or(part["refusal"].as_str())));
            }
            Some("function_call") => {
                self.calls.push((text("call_id"), text("name"), decode_tool_arguments(&text("arguments"))));
            }
            Some("custom_tool_call") => {
                self.calls.push((text("call_id"), text("name"), arguments_of(&text("input"))));
            }
            _ => return false,
        }
        true
    }
}

impl Sockets {
    /// The socket whose last exchange the request goes on from, or a new one. The conversations of a session and its
    /// subagents have the same headers, and none of them takes the socket of another.
    fn take(&self, headers: &Headers, body: &Body) -> Option<Socket> {
        let ready = &mut self.pool.lock().unwrap().ready;
        ready.retain(Socket::usable);
        let latest = |fits: &dyn Fn(&Option<Exchange>) -> bool| {
            ready.iter().rposition(|socket| socket.headers == *headers && fits(&socket.last))
        };
        let goes_on = |last: &Option<Exchange>| last.as_ref().is_some_and(|last| last.covers(body).is_some());
        let at = latest(&goes_on).or_else(|| latest(&Option::is_none))?;
        Some(ready.remove(at))
    }

    fn put(&self, socket: Socket) {
        let ready = &mut self.pool.lock().unwrap().ready;
        ready.retain(Socket::usable);
        if ready.len() >= KEPT {
            ready.remove(0);
        }
        ready.push(socket);
    }

    /// Opens a socket for the next request with these headers.
    fn open(self: &Arc<Self>, client: &reqwest::Client, url: &str, headers: Headers) {
        {
            let mut pool = self.pool.lock().unwrap();
            let paused = pool.paused_until.is_some_and(|until| Instant::now() < until);
            if paused || pool.opening.contains(&headers) {
                return;
            }
            pool.opening.push(headers.clone());
        }
        let (sockets, client, url) = (Arc::clone(self), client.clone(), url.to_owned());
        tokio::spawn(async move {
            let limits = sockets.limits;
            let opened = tokio::time::timeout(limits.open, connect(&client, &url, &headers)).await.ok().flatten();
            {
                let mut pool = sockets.pool.lock().unwrap();
                pool.opening.retain(|other| *other != headers);
                if opened.is_none() {
                    pool.paused_until = Some(Instant::now() + limits.pause);
                }
            }
            if let Some(stream) = opened {
                let (requests, asked) = mpsc::channel(1);
                tokio::spawn(serve(stream, asked, limits.silence));
                sockets.put(Socket { headers, good_until: Instant::now() + limits.age, requests, last: None });
            }
        });
    }
}

/// The handshake goes through the client of the HTTP requests, so a proxy counts here too.
async fn connect(client: &reqwest::Client, url: &str, headers: &Headers) -> Option<WebSocketStream<Upgraded>> {
    let key = generate_key();
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let request = request
        .header("openai-beta", "responses_websockets=2026-02-06")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", &key);
    let response = request.send().await.ok()?;
    let accept = derive_accept_key(key.as_bytes());
    let accepted = response.headers().get("sec-websocket-accept").is_some_and(|value| value == accept.as_str());
    if response.status() != StatusCode::SWITCHING_PROTOCOLS || !accepted {
        return None;
    }
    let stream = response.upgrade().await.ok()?;
    Some(WebSocketStream::from_raw_socket(stream, Role::Client, None).await)
}

/// Owns a socket and does one request at a time. Between them it reads on, which answers the pings of the endpoint and
/// shows when the socket is gone.
async fn serve<S>(mut socket: WebSocketStream<S>, mut requests: mpsc::Receiver<Request>, silence: Duration)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let Request { text, answer } = loop {
            tokio::select! {
                request = requests.recv() => match request {
                    Some(request) => break request,
                    None => return,
                },
                message = tokio::time::timeout(silence, socket.next()) => match message {
                    Ok(Some(Ok(message))) if !message.is_close() => {}
                    _ => return,
                },
            }
        };
        // An answer that nobody waits for any more is still paid for. Closing the socket ends it.
        let sent = tokio::select! {
            sent = socket.send(Message::text(text)) => sent.is_ok(),
            () = answer.closed() => false,
        };
        if !sent {
            return;
        }
        loop {
            let message = tokio::select! {
                message = socket.next() => message,
                () = answer.closed() => return,
            };
            let event = match message {
                Some(Ok(Message::Text(text))) => Event::read(&text),
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                // A ping. While the model thinks it can be the only sign that the connection works.
                Some(Ok(_)) => Event::default(),
            };
            let last = event.ends_the_answer();
            if answer.send(event).await.is_err() {
                return;
            }
            if last {
                break;
            }
        }
    }
}

#[derive(Default)]
struct Event {
    kind: String,
    text: String,
}

impl Event {
    fn read(text: &str) -> Self {
        #[derive(Deserialize)]
        struct Kind<'a> {
            #[serde(borrow, rename = "type")]
            kind: Cow<'a, str>,
        }
        let kind = serde_json::from_str::<Kind>(text).map(|event| event.kind.into_owned()).unwrap_or_default();
        // The text becomes one line of an event stream. In JSON only the space between values can hold a line break.
        Self { kind, text: text.replace(['\r', '\n'], " ") }
    }

    fn part(&self, name: &str) -> Value {
        let event: Value = serde_json::from_str(&self.text).unwrap_or_default();
        event[name].clone()
    }

    fn ends_the_answer(&self) -> bool {
        matches!(self.kind.as_str(), "response.completed" | "response.incomplete" | "response.failed" | "error")
    }
}

#[derive(Clone)]
pub(super) struct SocketTransport {
    pub(super) http: Arc<dyn HttpTransport>,
    pub(super) client: reqwest::Client,
    pub(super) sockets: Arc<Sockets>,
    /// Sees the quota, which an HTTP answer has in its headers.
    pub(super) observer: HeaderObserver,
}

impl HttpTransport for SocketTransport {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        let this = self.clone();
        Box::pin(async move {
            if let Some(headers) = socket_headers(&req) {
                if let Some(body) = Body::read(req.body.text()) {
                    if let Some(socket) = this.sockets.take(&headers, &body) {
                        if let Some(answer) = this.ask(socket, body, &cancel).await {
                            return answer;
                        }
                    }
                }
                this.sockets.open(&this.client, &req.url, headers);
            }
            this.http.post_sse(req, cancel).await
        })
    }
}

/// What a socket for this request opens with. A Persistent run is one long answer and marks its requests with a header of
/// their own: it stays on HTTP.
fn socket_headers(req: &HttpRequestSpec) -> Option<Headers> {
    let persistent = req.headers.iter().any(|(name, _)| name == LITE_HEADER);
    let of_the_body = |name: &str| matches!(name, "content-type" | "accept");
    (!persistent).then(|| req.headers.iter().filter(|(name, _)| !of_the_body(name)).cloned().collect())
}

impl SocketTransport {
    /// None: no answer began, because the socket was gone or the endpoint reported an error. The request goes out again
    /// over HTTP, and what comes back there counts.
    async fn ask(
        &self,
        mut socket: Socket,
        body: Body<'_>,
        cancel: &CancellationToken,
    ) -> Option<Result<HttpSseResponse, HttpTransportError>> {
        let last = socket.last.take();
        let text = body.message(last.as_ref().and_then(|last| Some((last.id.as_str(), last.covers(&body)?))));
        // A long request takes its time on a slow line.
        let first_event = self.sockets.limits.first_event + Duration::from_secs(text.len() as u64 / 100_000);
        let (answer, events) = mpsc::channel(256);
        socket.requests.send(Request { text, answer }).await.ok()?;
        let mut answer = Answer {
            events,
            first: None,
            socket: Some(socket),
            exchange: Some((body.told, Said::default())),
            sockets: Arc::clone(&self.sockets),
            observer: Arc::clone(&self.observer),
            over: false,
        };
        let first = tokio::select! {
            biased;
            () = cancel.cancelled() => return Some(Err(HttpTransportError::Cancelled)),
            first = answer.begin(first_event) => first?,
        };
        if first.kind == "error" {
            return None;
        }
        answer.first = Some(first);
        Some(Ok(HttpSseResponse { status: 200, stream: Box::pin(answer) }))
    }
}

/// The events of one answer in the form of an event stream.
struct Answer {
    events: mpsc::Receiver<Event>,
    first: Option<Event>,
    /// Goes back when the answer is complete.
    socket: Option<Socket>,
    /// The request, and what the answer says so far. None: it says something that no history repeats.
    exchange: Option<(Told, Said)>,
    sockets: Arc<Sockets>,
    observer: HeaderObserver,
    over: bool,
}

impl Answer {
    async fn begin(&mut self, first_event: Duration) -> Option<Event> {
        let mut event = tokio::time::timeout(first_event, self.events.recv()).await.ok()??;
        let begun = async {
            loop {
                if let Some(event) = self.accept(event) {
                    return Some(event);
                }
                event = self.events.recv().await?;
            }
        };
        tokio::time::timeout(DEFAULT_RESPONSE_HEADER_TIMEOUT, begun).await.ok()?
    }

    /// Lets through what belongs to the answer.
    fn accept(&mut self, event: Event) -> Option<Event> {
        match event.kind.as_str() {
            "codex.rate_limits" => {
                (self.observer)(&quota_headers(&serde_json::from_str(&event.text).unwrap_or_default()));
            }
            "response.output_item.done" => {
                let item = event.part("item");
                let add = |(told, mut said): (Told, Said)| said.add(&item).then_some((told, said));
                self.exchange = self.exchange.take().and_then(add);
            }
            _ => {}
        }
        if event.ends_the_answer() {
            self.over = true;
            // After an error the endpoint closes the socket.
            let socket = self.socket.take().filter(|_| event.kind != "error" && event.kind != "response.failed");
            if let Some(mut socket) = socket {
                // The next request can only go on from a complete answer.
                if event.kind == "response.completed" {
                    let id = event.part("response")["id"].as_str().map(str::to_owned);
                    socket.last = self.exchange.take().zip(id).map(|((told, said), id)| Exchange { told, said, id });
                }
                self.sockets.put(socket);
            }
        }
        (event.kind == "error" || event.kind.starts_with("response.")).then_some(event)
    }
}

impl Stream for Answer {
    type Item = Result<Bytes, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let event = match self.first.take() {
            Some(event) => Some(event),
            None if self.over => return Poll::Ready(None),
            None => match ready!(self.events.poll_recv(cx)) {
                Some(event) => self.accept(event),
                None => {
                    self.over = true;
                    return Poll::Ready(Some(Err(ProviderError::Transport {
                        message: "the socket closed before the end of the answer".into(),
                        retryable: true,
                    })));
                }
            },
        };
        // The rest goes on as a comment. The reader ends an answer after a minute in which nothing came.
        let line = event.map_or(Bytes::from_static(b":\n\n"), |event| format!("data: {}\n\n", event.text).into());
        Poll::Ready(Some(Ok(line)))
    }
}

/// The quota event in the form of the headers that an HTTP answer has.
fn quota_headers(event: &Value) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let mut put = |name: String, value: &Value| {
        let text = match value {
            Value::Null => return,
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(name.replace('_', "-")), HeaderValue::try_from(text)) {
            headers.insert(name, value);
        }
    };
    // Some models have a limit of their own. The event names it then.
    let limit = event["metered_limit_name"].as_str().or(event["limit_name"].as_str()).unwrap_or("codex");
    for window in ["primary", "secondary"] {
        for field in ["used_percent", "window_minutes", "reset_at"] {
            put(format!("x-{limit}-{window}-{field}"), &event["rate_limits"][window][field]);
        }
    }
    for field in ["has_credits", "unlimited", "balance"] {
        put(format!("x-codex-credits-{field}"), &event["credits"][field]);
    }
    headers
}

#[cfg(test)]
mod tests;
