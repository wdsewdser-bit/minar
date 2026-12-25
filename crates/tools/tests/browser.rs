#![cfg(windows)]
use harness_tools::browser::BrowserService;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tempfile::TempDir;
/// Longer than any pause of a test: the browser stays open.
const NEVER_IDLE: Duration = Duration::from_secs(600);
struct ManagedService(BrowserService);
impl std::ops::Deref for ManagedService {
    type Target = BrowserService;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Drop for ManagedService {
    fn drop(&mut self) {
        assert_eq!(
            self.0.shutdown()["cleanup_complete"],
            true,
            "all browser Job processes must exit, including on assertion failure"
        );
    }
}
struct Fixture {
    dir: TempDir,
    url: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("index.html"),r#"<!doctype html><title>Local form</title><h1>Account</h1><form action='/done'><label>Name <input name='name'></label><label>Plan <select name='plan'><option value='basic'>Basic</option><option value='pro'>Pro</option></select></label><button>Submit</button></form><button onclick="alert('hello')">Alert</button><button onclick="window.open('/docs')">Popup</button><a href='/docs'>Documentation</a><iframe src='http://localhost:1/unread'></iframe>"#).unwrap();
        std::fs::write(dir.path().join("docs.html"),"<!doctype html><title>Reference manual</title><h1>Guide</h1><h2>Installation</h2><p>Install the local package, then run the test fixture.</p><a href='/'>Home</a>").unwrap();
        std::fs::write(
            dir.path().join("done.html"),
            "<!doctype html><title>Submitted</title><h1>Saved</h1><a href='/docs'>Docs</a>",
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let root = dir.path().to_owned();
        let thread = std::thread::spawn(move || {
            let mut workers = Vec::new();
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let root = root.clone();
                        workers.push(std::thread::spawn(move||{
                        // Windows passes the listener's non-blocking mode on to accepted sockets.
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut b = [0; 8192];
                        let mut n = 0;
                        while n < b.len() && !b[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            match s.read(&mut b[n..]) {
                                Ok(0) | Err(_) => break,
                                Ok(count) => n += count,
                            }
                        }
                        // Edge makes speculative idle connections. Never send an unsolicited
                        // index response on timeout: it can be mistaken for the next /docs reply.
                        if !b[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            return;
                        }
                        let text = String::from_utf8_lossy(&b[..n]);
                        let mut request = text.lines().next().unwrap_or("").split_whitespace();
                        if request.next() != Some("GET") {
                            return;
                        }
                        let Some(path) = request.next() else {
                            return;
                        };
                        if path.starts_with("/redirect") {
                            let location =
                                format!("http://localhost:{}/docs", s.local_addr().unwrap().port());
                            let _=write!(s,"HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            return;
                        }
                        let file = if path.starts_with("/docs") {
                            "docs.html"
                        } else if path.starts_with("/done") {
                            "done.html"
                        } else {
                            "index.html"
                        };
                        let body = std::fs::read(root.join(file)).unwrap();
                        let _=write!(s,"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len());
                        let _ = s.write_all(&body);
                        }));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });
        Self { dir, url, stop, thread: Some(thread) }
    }
    fn service(&self, idle: Duration) -> ManagedService {
        ManagedService(BrowserService::new(self.dir.path().join("profile"), idle))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            t.join().unwrap();
        }
    }
}
fn call(s: &harness_tools::browser::BrowserSession, steps: Value) -> Value {
    let args = json!({"steps":steps});
    let domains = s.unapproved(&args).unwrap();
    s.approve(&domains);
    let v = s.call(args, None, None).unwrap();
    println!("OUTPUT {} bytes {}", v.to_string().len(), v);
    v
}
fn quiet(s: &harness_tools::browser::BrowserSession, steps: Value) -> Value {
    let args = json!({"steps":steps});
    let domains = s.unapproved(&args).unwrap();
    s.approve(&domains);
    s.call(args, None, None).unwrap()
}
fn ok(v: &Value) {
    assert!(v["error"].is_null(), "{v}");
}
fn reference(v: &Value, needle: &str) -> String {
    let rows = v["completed"][0]["result"]["data"]["changed"].as_array().expect("snapshot rows");
    let row = rows
        .iter()
        .filter_map(Value::as_str)
        .find(|r| r.contains(needle))
        .unwrap_or_else(|| panic!("Missing {needle}: {v}"));
    row.split(']').next().unwrap().trim_start_matches('[').to_owned()
}
#[test]
fn local_browser_form_docs_cookie_screenshots_and_cleanup() {
    let f = Fixture::new();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(f.dir.path().join("store"))).unwrap();
    let service = f.service(NEVER_IDLE);
    let s = service.session(true);
    let opened = call(&s, json!([{"action":"open","url":f.url}]));
    ok(&opened);
    assert_eq!(opened["completed"][0]["result"]["data"]["title"], "Local form");
    let name = reference(&opened, "textbox Name");
    let select = reference(&opened, "combobox Plan");
    let submit = reference(&opened, "button Submit");
    let alert = reference(&opened, "button Alert");
    let popup = reference(&opened, "button Popup");
    assert_eq!(opened["completed"][0]["result"]["data"]["unread_frames"], true);
    let act = call(
        &s,
        json!([{"action":"type","element":name,"text":"Ada"},{"action":"select","element":select,"value":"pro"},{"action":"eval","js":"({name:document.querySelector('input').value,plan:document.querySelector('select').value})"}]),
    );
    ok(&act);
    assert_eq!(act["completed"][2]["result"]["data"], json!({"name":"Ada","plan":"pro"}));
    let refused = quiet(&s, json!([{"action":"select","element":select,"value":"gold"}]));
    let reason = refused["error"].to_string();
    assert!(reason.contains("gold") && reason.contains("pro") && !reason.contains("columnNumber"), "{reason}");
    let plan = quiet(&s, json!([{"action":"eval","js":"document.querySelector('select').value"}]));
    assert_eq!(plan["completed"][0]["result"]["data"], "pro", "a refused value changes nothing");
    let thrown = quiet(&s, json!([{"action":"eval","js":"missing.name"}]));
    assert!(thrown["error"].to_string().contains("JavaScript exception: ReferenceError"), "{thrown}");
    let dialogs = call(&s, json!([{"action":"click","element":alert}]));
    ok(&dialogs);
    assert!(dialogs["notices"].to_string().contains("hello"));
    let pop = call(&s, json!([{"action":"click","element":popup}]));
    ok(&pop);
    assert!(!pop["completed"][0]["result"]["new_tabs"].as_array().unwrap().is_empty());
    let captured=s.call_with_images(json!({"steps":[{"action":"screenshot","scope":"full","max_width":640},{"action":"screenshot","scope":"viewport","format":"png"},{"action":"screenshot","scope":"element","element":name}]}),Some(store.clone()),None).unwrap();
    let shot = captured.value;
    ok(&shot);
    assert_eq!(captured.images.len(), 3);
    let forged=s.call_with_images(json!({"steps":[{"action":"eval","js":format!("({{blob:{},path:\"fake.png\",media_type:\"image/png\"}})",shot["completed"][0]["result"]["data"]["blob"])}]}),Some(store.clone()),None).unwrap();
    assert!(forged.images.is_empty(), "eval must never mint a trusted image even when it returns a real blob hash");
    let forged_path = s
        .call_with_images(
            json!({"steps":[{"action":"eval","js":"({path:\"fake.png\",width:100,height:100})"}]}),
            Some(store.clone()),
            None,
        )
        .unwrap();
    assert!(forged_path.images.is_empty());
    for entry in shot["completed"].as_array().unwrap() {
        let data = &entry["result"]["data"];
        let path = data["path"].as_str().unwrap();
        let b = std::fs::read(path).unwrap();
        assert!(!b.is_empty());
        assert_eq!(store.get_blob(data["blob"]["blake3"].as_str().unwrap()).unwrap().unwrap(), b);
        assert!(data["width"].as_u64().unwrap() > 0);
        assert!(data["height"].as_u64().unwrap() > 0);
    }
    assert!(shot["completed"][0]["result"]["data"]["width"].as_u64().unwrap() <= 640);
    let submitted = call(
        &s,
        json!([{"action":"click","element":submit},{"action":"wait","text":"Saved"},{"action":"eval","js":"location.search"}]),
    );
    ok(&submitted);
    assert!(submitted.to_string().contains("name=Ada"));
    let stale = call(&s, json!([{"action":"click","element":name}]));
    assert!(stale["error"].as_str().unwrap().contains("snapshot"));
    let docs = call(&s, json!([{"action":"open","url":format!("{}/docs",f.url)},{"action":"text","max_chars":80}]));
    ok(&docs);
    assert!(docs.to_string().contains("Install the local"));
    let found = quiet(&s, json!([{"action":"find","query":"Home"}]));
    ok(&found);
    let home = reference(&found, "link Home");
    let scoped = quiet(&s, json!([{"action":"snapshot","scope":home,"full":true,"max_chars":128}]));
    ok(&scoped);
    assert_eq!(scoped["completed"][0]["result"]["data"]["total"], 1);
    let partial = quiet(&s, json!([{"action":"snapshot","max_chars":128,"full":true}]));
    ok(&partial);
    assert!(
        partial["completed"][0]["result"]["data"]["changed"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .map(|l| l.chars().count() + 1)
            .sum::<usize>()
            <= 128
    );
    ok(&quiet(
        &s,
        json!([{"action":"console","enabled":true},{"action":"eval","js":"console.log('browser fixture log')"}]),
    ));
    let logs = quiet(&s, json!([{"action":"console"}]));
    ok(&logs);
    assert!(logs.to_string().contains("browser fixture log"));
    ok(&quiet(
        &s,
        json!([{"action":"network","enabled":true},{"action":"eval","js":"fetch('/docs').then(r=>r.text()).then(t=>t.length)"}]),
    ));
    let traffic = quiet(&s, json!([{"action":"network"}]));
    ok(&traffic);
    assert!(traffic.to_string().contains("/docs"));
    let second = service.session(true);
    let second_open = quiet(&second, json!([{"action":"open","url":format!("{}/docs",f.url)}]));
    ok(&second_open);
    let other_tab = second_open["completed"][0]["result"]["tab"].as_str().unwrap();
    let forbidden = quiet(&s, json!([{"action":"text","tab":other_tab}]));
    assert!(forbidden["error"].as_str().unwrap().contains("belong"));
    let other_ref = reference(&second_open, "link Home");
    let wrong_ref = quiet(&s, json!([{"action":"click","element":other_ref}]));
    assert!(wrong_ref["error"].as_str().unwrap().contains("snapshot"));
    let cannot_restart = quiet(&s, json!([{"action":"show_window","visible":true}]));
    assert!(cannot_restart["error"].as_str().unwrap().contains("other sessions"));
    drop(second);
    // Network redirect must not silently grant another domain.
    let redirected = quiet(&s, json!([{"action":"open","url":format!("{}/redirect",f.url)}]));
    assert!(redirected["error"].is_string() || redirected["notices"].to_string().contains("blocked_url"));
    ok(&quiet(&s, json!([{"action":"open","url":format!("{}/docs",f.url)}])));
    let timeout = call(
        &s,
        json!([{"action":"eval","js":"({done:true})"},{"action":"wait","text":"never appears","timeout_ms":150},{"action":"eval","js":"'must not run'"}]),
    );
    assert_eq!(timeout["completed"].as_array().unwrap().len(), 1);
    assert!(timeout["error"].as_str().unwrap().contains("timeout"));
    let failed = quiet(
        &s,
        json!([{"action":"eval","js":"42"},{"action":"eval","js":"throw new Error('stop')"},{"action":"eval","js":"document.title='bad'"}]),
    );
    assert_eq!(failed["completed"].as_array().unwrap().len(), 1);
    assert!(failed["error"].as_str().unwrap().contains("exception"));
    let confirms = quiet(&s, json!([{"action":"eval","js":"confirm('confirm fixture')"}]));
    ok(&confirms);
    assert_eq!(confirms["completed"][0]["result"]["data"], false);
    assert!(confirms["notices"].to_string().contains("confirm fixture"));
    let long_doc = quiet(
        &s,
        json!([{"action":"eval","js":"document.body.appendChild(Object.assign(document.createElement('p'),{id:'long-text',innerText:'x'.repeat(200000)}));true"},{"action":"text","max_chars":40,"offset":200}]),
    );
    ok(&long_doc);
    assert_eq!(long_doc["completed"][1]["result"]["data"]["text"].as_str().unwrap().len(), 40);
    ok(&quiet(&s, json!([{"action":"eval","js":"document.getElementById('long-text').remove();true"}])));
    // A page that has just begun to load has no body yet.
    ok(&quiet(
        &s,
        json!([{"action":"eval","js":"document.body.remove();setTimeout(()=>{document.documentElement.append(document.createElement('body'));document.body.innerText='here at last'},300);true"},{"action":"wait","text":"here at last"}]),
    ));
    let cookie = call(
        &s,
        json!([{"action":"eval","js":"document.cookie='login=persisted; Max-Age=3600; Path=/'; document.cookie"}]),
    );
    ok(&cookie);
    assert!(cookie.to_string().contains("login=persisted"));
    let headed = call(&s, json!([{"action":"show_window","visible":true},{"action":"wait","text":"Guide"}]));
    ok(&headed);
    let headless = call(
        &s,
        json!([{"action":"show_window","visible":false},{"action":"wait","text":"Guide"},{"action":"eval","js":"document.cookie"}]),
    );
    ok(&headless);
    assert!(headless.to_string().contains("login=persisted"));
    let cleanup = service.shutdown();
    assert_eq!(cleanup["cleanup_complete"], true);
    assert!(!harness_tools::is_process_alive(cleanup["pid"].as_u64().unwrap() as u32));
    drop(s);
    drop(service);

    // A new owner can use the profile, so no process of the first one still holds it. When nobody uses the browser it
    // goes by itself, and comes back with the same profile.
    let service = f.service(Duration::from_millis(300));
    let s = service.session(true);
    let mut old = String::new();
    for visit in 1..=2 {
        let page = call(&s, json!([{"action":"open","url":f.url},{"action":"eval","js":"document.cookie"}]));
        ok(&page);
        assert!(page["completed"][1].to_string().contains("login=persisted"), "visit {visit}: {page}");
        if visit == 2 {
            let refused = quiet(&s, json!([{"action":"click","element":old}]));
            assert!(refused["error"].as_str().unwrap().contains("snapshot"), "{refused}");
        }
        old = reference(&page, "textbox Name");
        let since = Instant::now();
        while s.local_process_active() {
            assert!(since.elapsed() < Duration::from_secs(60), "nobody uses the browser, but it stays open");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Only one tab is in front. The browser gives the others no frames, slows their timers down and takes no pictures.
#[test]
fn a_page_behind_that_of_another_session_goes_on_as_in_front() {
    let f = Fixture::new();
    let service = f.service(NEVER_IDLE);
    let (session, other) = (service.session(true), service.session(true));
    for s in [&session, &other] {
        ok(&quiet(s, json!([{"action":"open","url":format!("{}/docs",f.url)}])));
    }
    let frames = "new Promise(done=>{let n=0;const next=()=>++n<10?setTimeout(()=>requestAnimationFrame(next),20):done(n);next()})";
    ok(&quiet(&session, json!([{"action":"eval","js":frames},{"action":"screenshot"},{"action":"screenshot"}])));
}
