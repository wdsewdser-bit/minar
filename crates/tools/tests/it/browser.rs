//! The browser tool with the real browser of the system, on pages of a local server. Windows always has one. Elsewhere
//! these tests are run by name, on a system with a browser and a display:
//! `cargo test -p harness-tools --test it -- --ignored browser::`.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use harness_store::{Store, StoreConfig};
use harness_tools::browser::{BrowserService, BrowserSession};
use harness_tools::is_process_alive;
use serde_json::{json, Value};
use tempfile::TempDir;

const FORM: &str = "<!doctype html><title>Local form</title><h1>Account</h1><form action='/done'>\
    <label>Name <input name='name'></label>\
    <label>Plan <select name='plan'><option value='basic'>Basic</option><option value='pro'>Pro</option></select></label>\
    <button>Submit</button></form>\
    <button onclick=\"alert('hello')\">Alert</button><button onclick=\"window.open('/docs')\">Popup</button>\
    <iframe src='http://localhost:1/unread'></iframe>";
const DOCS: &str = "<!doctype html><title>Reference manual</title><h1>Guide</h1><h2>Installation</h2>\
    <p>Install the local package, then run the test fixture.</p><a href='/'>Home</a>";
const DONE: &str = "<!doctype html><title>Submitted</title><h1>Saved</h1>";

/// The address of a page. The server answers until the tests end.
fn page(path: &str) -> String {
    static SERVER: OnceLock<u16> = OnceLock::new();
    let port = SERVER.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                thread::spawn(move || answer(&stream, port));
            }
        });
        port
    });
    format!("http://127.0.0.1:{port}{path}")
}

/// The browser also opens connections in advance. One without a request gets no answer.
fn answer(mut stream: &TcpStream, port: u16) {
    let mut lines = BufReader::new(stream).lines().map_while(Result::ok);
    let Some(request) = lines.next() else { return };
    lines.take_while(|line| !line.is_empty()).for_each(drop);
    let path = request.split(['?', ' ']).nth(1).unwrap_or_default();
    let (head, body) = match path {
        "/redirect" => (format!("302 Found\r\nLocation: http://localhost:{port}/docs"), ""),
        "/docs" => ("200 OK".into(), DOCS),
        "/done" => ("200 OK".into(), DONE),
        _ => ("200 OK".into(), FORM),
    };
    let kind = "Content-Type: text/html\r\nConnection: close";
    let _ = write!(stream, "HTTP/1.1 {head}\r\n{kind}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
}

struct Browser {
    service: BrowserService,
    _profile: Arc<TempDir>,
}

impl Browser {
    fn new(profile: &Arc<TempDir>, idle: Duration) -> Arc<Self> {
        let service = BrowserService::new(profile.path().join("profile"), idle);
        Arc::new(Self { service, _profile: profile.clone() })
    }

    /// One browser serves all tests that do not start it again. The last of them ends it.
    fn shared() -> Arc<Self> {
        static SHARED: Mutex<Weak<Browser>> = Mutex::new(Weak::new());
        let mut shared = SHARED.lock().unwrap();
        shared.upgrade().unwrap_or_else(|| {
            let browser = Self::new(&Arc::new(TempDir::new().unwrap()), LONG);
            *shared = Arc::downgrade(&browser);
            browser
        })
    }

    fn session(self: &Arc<Self>) -> Session {
        Session { browser: self.service.session(true), _owner: self.clone() }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let end = self.service.shutdown();
        assert!(thread::panicking() || end["cleanup_complete"] == true, "a process of the browser is left: {end}");
    }
}

/// Only catches a hang.
const LONG: Duration = Duration::from_secs(60);

struct Session {
    browser: BrowserSession,
    _owner: Arc<Browser>,
}

impl Session {
    /// The result of a batch whose domains the user has allowed.
    fn run(&self, steps: Value) -> Value {
        let args = json!({ "steps": steps });
        self.browser.approve(&self.browser.unapproved(&args).unwrap());
        self.browser.call(args, None, None).unwrap()
    }

    /// What each step of a batch returned.
    fn steps(&self, steps: Value) -> Vec<Value> {
        let result = self.run(steps);
        assert!(result["error"].is_null(), "{result}");
        result["completed"].as_array().unwrap().iter().map(|step| step["result"]["data"].clone()).collect()
    }

    fn step(&self, step: Value) -> Value {
        self.steps(json!([step])).remove(0)
    }

    fn open(&self, path: &str) -> Value {
        self.step(json!({"action": "open", "url": page(path)}))
    }

    fn eval(&self, js: &str) -> Value {
        self.step(json!({"action": "eval", "js": js}))
    }

    /// The error of a batch and how many of its steps were done.
    fn fails(&self, steps: Value) -> (String, usize) {
        let result = self.run(steps);
        let error = result["error"].as_str().unwrap_or_else(|| panic!("no error: {result}"));
        (error.to_owned(), result["completed"].as_array().unwrap().len())
    }
}

/// The number of the element whose row in a snapshot contains the text.
fn element(snapshot: &Value, text: &str) -> String {
    let mut rows = snapshot["changed"].as_array().unwrap().iter().filter_map(Value::as_str);
    let row = rows.find(|row| row.contains(text)).unwrap_or_else(|| panic!("no {text}: {snapshot}"));
    row[1..row.find(']').unwrap()].to_owned()
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn a_form_is_filled_in_and_sent() {
    let session = Browser::shared().session();
    let form = session.open("/");
    assert_eq!(form["title"], "Local form");
    assert_eq!(form["unread_frames"], true, "a frame that was not read is reported");
    let [name, plan, submit] = ["textbox Name", "combobox Plan", "button Submit"].map(|text| element(&form, text));
    session.steps(json!([
        {"action": "type", "element": name, "text": "Ada"},
        {"action": "select", "element": plan, "value": "pro"},
    ]));
    let (refused, _) = session.fails(json!([{"action": "select", "element": plan, "value": "gold"}]));
    assert!(refused.contains("gold") && refused.contains("pro") && !refused.contains("columnNumber"), "{refused}");
    let sent = session.steps(json!([
        {"action": "click", "element": submit},
        {"action": "wait", "text": "Saved"},
        {"action": "eval", "js": "location.search"},
    ]));
    assert_eq!(sent[2], "?name=Ada&plan=pro", "a refused value changes nothing");
    let (stale, _) = session.fails(json!([{"action": "click", "element": name}]));
    assert!(stale.contains("run snapshot again"), "{stale}");
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn a_key_reaches_the_element() {
    let session = Browser::shared().session();
    let name = element(&session.open("/"), "textbox Name");
    session.steps(json!([{"action": "press", "element": name, "key": "Enter"}, {"action": "wait", "text": "Saved"}]));
    assert_eq!(session.eval("location.pathname"), "/done");
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn a_dialog_is_answered_with_no_and_reported() {
    let session = Browser::shared().session();
    let alert = element(&session.open("/"), "button Alert");
    let said = session.run(json!([{"action": "click", "element": alert}]));
    assert!(said["error"].is_null() && said["notices"].to_string().contains("hello"), "{said}");
    let asked = session.run(json!([{"action": "eval", "js": "confirm('Delete it?')"}]));
    assert_eq!(asked["completed"][0]["result"]["data"], false);
    assert!(asked["notices"].to_string().contains("Delete it?"), "{asked}");
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn a_page_that_another_one_opens_is_a_tab_of_the_session() {
    let session = Browser::shared().session();
    let popup = element(&session.open("/"), "button Popup");
    let clicked = session.run(json!([{"action": "click", "element": popup}]));
    let tab = clicked["completed"][0]["result"]["new_tabs"][0].as_str().unwrap_or_else(|| panic!("no tab: {clicked}"));
    session.steps(json!([{"action": "wait", "tab": tab, "text": "Install the local package"}]));
    assert_eq!(session.eval("document.title"), "Reference manual", "the tab that was used last");
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn screenshots_are_stored_and_a_script_cannot_pass_something_off_as_one() {
    let session = Browser::shared().session();
    let name = element(&session.open("/"), "textbox Name");
    let dir = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(dir.path())).unwrap();
    let call = |steps: Value| {
        let result = session.browser.call_with_images(json!({ "steps": steps }), Some(store.clone()), None).unwrap();
        assert!(result.value["error"].is_null(), "{}", result.value);
        result
    };
    let taken = call(json!([
        {"action": "screenshot", "scope": "full", "max_width": 640},
        {"action": "screenshot", "scope": "viewport", "format": "png"},
        {"action": "screenshot", "scope": "element", "element": name},
    ]));
    assert_eq!(taken.images.len(), 3);
    for (step, image) in taken.value["completed"].as_array().unwrap().iter().zip(&taken.images) {
        let shot = &step["result"]["data"];
        assert_eq!((&shot["width"], &shot["height"]), (&json!(image.width), &json!(image.height)));
        assert!(image.width > 0 && image.height > 0);
        let file = std::fs::read(Path::new(&image.path)).unwrap();
        assert_eq!(store.get_blob(shot["blob"]["blake3"].as_str().unwrap()).unwrap(), Some(file));
    }
    assert!(taken.images[0].width <= 640);

    let real = &taken.value["completed"][0]["result"]["data"]["blob"];
    let blob = format!("({{blob:{real},path:'fake.png',media_type:'image/png'}})");
    let claimed = call(json!([
        {"action": "eval", "js": blob},
        {"action": "eval", "js": "({path:'fake.png',width:100,height:100})"},
    ]));
    assert!(claimed.images.is_empty());
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn a_long_page_is_read_in_parts() {
    let session = Browser::shared().session();
    session.open("/docs");
    let start = session.step(json!({"action": "text", "max_chars": 80}));
    assert!(start["text"].as_str().unwrap().contains("Install the local"), "{start}");
    let home = element(&session.step(json!({"action": "find", "query": "home"})), "link Home");
    let scoped = session.step(json!({"action": "snapshot", "scope": home, "full": true, "max_chars": 128}));
    assert_eq!(scoped["total"], 1);

    session.eval("document.body.innerHTML=('<button>'+'x'.repeat(50)+'</button>').repeat(3)+'y'.repeat(200000);true");
    let part = session.step(json!({"action": "snapshot", "max_chars": 128}));
    let rows = part["changed"].as_array().unwrap();
    let length: usize = rows.iter().map(|row| row.as_str().unwrap().chars().count() + 1).sum();
    assert!(!rows.is_empty() && length <= 128, "{part}");
    assert_eq!((&part["total"], &part["next_offset"]), (&json!(3), &json!(rows.len())));
    let middle = session.step(json!({"action": "text", "max_chars": 40, "offset": 400}));
    assert_eq!((&middle["text"], &middle["next_offset"]), (&json!("y".repeat(40)), &json!(440)));
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn text_is_waited_for_in_a_page_that_has_no_body_yet() {
    let session = Browser::shared().session();
    session.open("/docs");
    let late =
        "document.body.remove();setTimeout(()=>{document.documentElement.append(document.createElement('body'));\
        document.body.innerText='here at last'},300);true";
    session.steps(json!([{"action": "eval", "js": late}, {"action": "wait", "text": "here at last"}]));
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn the_console_and_the_requests_of_a_page_are_recorded_on_request() {
    let session = Browser::shared().session();
    session.open("/docs");
    for (action, js, expected) in [
        ("console", "console.log('from the page')", "from the page"),
        ("network", "fetch('/docs?again').then(r=>r.text()).then(t=>t.length)", "/docs?again"),
    ] {
        session.steps(json!([{"action": action, "enabled": true}, {"action": "eval", "js": js}]));
        let seen = session.step(json!({ "action": action }));
        assert!(seen["entries"].to_string().contains(expected), "{seen}");
    }
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn a_session_reaches_nothing_of_another_one() {
    let browser = Browser::shared();
    let (session, other) = (browser.session(), browser.session());
    session.open("/docs");
    let theirs = other.run(json!([{"action": "open", "url": page("/docs")}]))["completed"][0]["result"].clone();
    for (step, expected) in [
        (json!({"action": "text", "tab": theirs["tab"]}), "Tab does not belong to this session"),
        (json!({"action": "click", "element": element(&theirs["data"], "link Home")}), "run snapshot again"),
        (json!({"action": "show_window", "visible": true}), "while other sessions own tabs"),
    ] {
        let (refused, _) = session.fails(json!([step]));
        assert!(refused.contains(expected), "{refused}");
    }
}

/// A page behind another one gets no frames and only slow timers, and no picture can be taken of it.
#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn a_page_goes_on_while_others_are_opened() {
    let browser = Browser::shared();
    let (session, other) = (browser.session(), browser.session());
    let opened = session.run(json!([{"action": "open", "url": page("/")}]))["completed"][0]["result"].clone();
    session
        .eval("window.states=[];document.addEventListener('visibilitychange',()=>states.push(document.hidden));true");
    other.open("/docs");
    assert_eq!(session.eval("states"), json!([]), "the page of another session does not cover it");

    session.step(json!({"action": "click", "element": element(&opened["data"], "button Popup")}));
    let frames =
        "new Promise(done=>{let n=0;const next=()=>++n<10?setTimeout(()=>requestAnimationFrame(next),20):done(n);\
        next()})";
    session.steps(json!([
        {"action": "eval", "tab": opened["tab"], "js": frames},
        {"action": "screenshot"},
        {"action": "screenshot", "scope": "full"},
    ]));
    assert_ne!(session.eval("states"), json!([]), "its popup had covered it");
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn a_redirect_leads_to_no_domain_that_was_not_allowed() {
    let session = Browser::shared().session();
    let result = session.run(json!([{"action": "open", "url": page("/redirect")}]));
    assert!(result["error"].is_string() || result["notices"].to_string().contains("blocked_url"), "{result}");
    assert_ne!(session.eval("document.title"), "Reference manual");
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn a_step_that_fails_ends_its_batch() {
    let session = Browser::shared().session();
    session.open("/docs");
    for (step, expected) in [
        (json!({"action": "wait", "text": "never appears", "timeout_ms": 150}), "Step timeout"),
        (json!({"action": "eval", "js": "missing.name"}), "JavaScript exception: ReferenceError"),
    ] {
        let (error, done) = session
            .fails(json!([{"action": "eval", "js": "42"}, step, {"action": "eval", "js": "document.title='bad'"}]));
        assert!(error.contains(expected), "{error}");
        assert_eq!(done, 1);
        assert_eq!(session.eval("document.title"), "Reference manual");
    }
}

const LOG_IN: &str = "document.cookie='login=kept; Max-Age=3600; Path=/'";

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn a_login_in_the_visible_window_outlives_the_window_and_the_browser() {
    let profile = Arc::new(TempDir::new().unwrap());
    let browser = Browser::new(&profile, LONG);
    let session = browser.session();
    session.open("/docs");
    session.steps(json!([
        {"action": "show_window", "visible": true},
        {"action": "wait", "text": "Guide"},
        {"action": "eval", "js": LOG_IN},
    ]));
    let hidden = session.steps(json!([
        {"action": "show_window", "visible": false},
        {"action": "wait", "text": "Guide"},
        {"action": "eval", "js": "document.cookie"},
    ]));
    assert_eq!(hidden[2], "login=kept");

    let end = browser.service.shutdown();
    assert_eq!(end["cleanup_complete"], true);
    assert!(!is_process_alive(end["pid"].as_u64().unwrap() as u32));
    let next = Browser::new(&profile, LONG).session();
    next.open("/docs");
    assert_eq!(next.eval("document.cookie"), "login=kept");
}

#[test]
#[cfg_attr(not(windows), ignore = "needs an installed browser")]
fn an_idle_browser_ends_and_the_next_call_starts_it_again() {
    let browser = Browser::new(&Arc::new(TempDir::new().unwrap()), Duration::from_millis(100));
    let session = browser.session();
    let opened = session.steps(json!([{"action": "open", "url": page("/")}, {"action": "eval", "js": LOG_IN}]));
    let limit = Instant::now() + LONG;
    while session.browser.local_process_active() {
        assert!(Instant::now() < limit, "the idle browser goes on");
        thread::sleep(Duration::from_millis(10));
    }
    let again = session.run(json!([
        {"action": "open", "url": page("/")},
        {"action": "eval", "js": "document.cookie"},
        {"action": "click", "element": element(&opened[0], "textbox Name")},
    ]));
    assert_eq!(again["completed"][1]["result"]["data"], "login=kept");
    assert!(again["error"].as_str().unwrap().contains("run snapshot again"), "{again}");
}
