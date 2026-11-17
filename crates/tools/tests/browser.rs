#![cfg(windows)]
use std::{io::{Read,Write}, net::TcpListener, sync::{Arc,atomic::{AtomicBool,Ordering}}, time::Duration};
use harness_tools::browser::BrowserService;
use serde_json::{json,Value};
use tempfile::TempDir;
struct Fixture { dir:TempDir,url:String,stop:Arc<AtomicBool>,thread:Option<std::thread::JoinHandle<()>> }
impl Fixture {
    fn new()->Self {
        let dir=TempDir::new().unwrap();
        std::fs::write(dir.path().join("index.html"),r#"<!doctype html><title>Local form</title><h1>Account</h1><form action='/done'><label>Name <input name='name'></label><label>Plan <select name='plan'><option value='basic'>Basic</option><option value='pro'>Pro</option></select></label><button>Submit</button></form><button onclick="alert('hello')">Alert</button><button onclick="window.open('/docs')">Popup</button><a href='/docs'>Documentation</a><iframe src='http://localhost:1/unread'></iframe>"#).unwrap();
        std::fs::write(dir.path().join("docs.html"),"<!doctype html><title>Reference manual</title><h1>Guide</h1><h2>Installation</h2><p>Install the local package, then run the test fixture.</p><a href='/'>Home</a>").unwrap();
        std::fs::write(dir.path().join("done.html"),"<!doctype html><title>Submitted</title><h1>Saved</h1><a href='/docs'>Docs</a>").unwrap();
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();listener.set_nonblocking(true).unwrap();let url=format!("http://{}",listener.local_addr().unwrap());
        let stop=Arc::new(AtomicBool::new(false));let flag=stop.clone();let root=dir.path().to_owned();
        let thread=std::thread::spawn(move||{while !flag.load(Ordering::Relaxed){match listener.accept(){Ok((mut s,_))=>{let _=s.set_read_timeout(Some(Duration::from_secs(1)));let mut b=[0;8192];let n=s.read(&mut b).unwrap_or(0);let text=String::from_utf8_lossy(&b[..n]);let path=text.split_whitespace().nth(1).unwrap_or("/");let file=if path.starts_with("/docs"){"docs.html"}else if path.starts_with("/done"){"done.html"}else{"index.html"};let body=std::fs::read(root.join(file)).unwrap();let _=write!(s,"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len());let _=s.write_all(&body);},Err(_)=>std::thread::sleep(Duration::from_millis(5))}}});
        Self{dir,url,stop,thread:Some(thread)}
    }
    fn service(&self)->BrowserService{BrowserService::new(self.dir.path().join("profile"),Duration::from_secs(2))}
}
impl Drop for Fixture{fn drop(&mut self){self.stop.store(true,Ordering::Relaxed);if let Some(t)=self.thread.take(){t.join().unwrap();}}}
fn call(s:&harness_tools::browser::BrowserSession,steps:Value)->Value{
    let args=json!({"steps":steps});let domains=s.unapproved(&args).unwrap();s.approve(&domains);
    let v=s.call(args,None,None).unwrap();println!("OUTPUT {} bytes {}",v.to_string().len(),v);v
}
fn ok(v:&Value){assert!(v["error"].is_null(),"{v}");}
fn reference(v:&Value,needle:&str)->String{
    let rows=v["completed"][0]["result"]["data"]["changed"].as_array().expect("snapshot rows");
    let row=rows.iter().filter_map(Value::as_str).find(|r|r.contains(needle)).unwrap_or_else(||panic!("Missing {needle}: {v}"));row.split(']').next().unwrap().trim_start_matches('[').to_owned()
}
#[test]
fn local_browser_form_docs_cookie_screenshots_and_cleanup(){
    let f=Fixture::new();let service=f.service();let s=service.session(true);
    let opened=call(&s,json!([{"action":"open","url":f.url}]));ok(&opened);assert_eq!(opened["completed"][0]["result"]["data"]["title"],"Local form");
    let name=reference(&opened,"textbox Name");let select=reference(&opened,"combobox Plan");let submit=reference(&opened,"button Submit");let alert=reference(&opened,"button Alert");let popup=reference(&opened,"button Popup");
    assert_eq!(opened["completed"][0]["result"]["data"]["unread_frames"],true);
    let act=call(&s,json!([{"action":"type","element":name,"text":"Ada"},{"action":"select","element":select,"value":"pro"},{"action":"eval","js":"({name:document.querySelector('input').value,plan:document.querySelector('select').value})"}]));ok(&act);assert_eq!(act["completed"][2]["result"]["data"],json!({"name":"Ada","plan":"pro"}));
    let dialogs=call(&s,json!([{"action":"click","element":alert}]));ok(&dialogs);assert!(dialogs["notices"].to_string().contains("hello"));
    let pop=call(&s,json!([{"action":"click","element":popup}]));ok(&pop);assert!(!pop["completed"][0]["result"]["new_tabs"].as_array().unwrap().is_empty());
    let shot=call(&s,json!([{"action":"screenshot","scope":"full","max_width":640},{"action":"screenshot","scope":"viewport","format":"png"},{"action":"screenshot","scope":"element","element":name}]));ok(&shot);
    for entry in shot["completed"].as_array().unwrap(){let data=&entry["result"]["data"];let path=data["path"].as_str().unwrap();let b=std::fs::read(path).unwrap();assert!(!b.is_empty());assert!(data["width"].as_u64().unwrap()>0);assert!(data["height"].as_u64().unwrap()>0);}
    assert!(shot["completed"][0]["result"]["data"]["width"].as_u64().unwrap()<=640);
    let submitted=call(&s,json!([{"action":"click","element":submit},{"action":"wait","text":"Saved"},{"action":"eval","js":"location.search"}]));ok(&submitted);assert!(submitted.to_string().contains("name=Ada"));
    let stale=call(&s,json!([{"action":"click","element":name}]));assert!(stale["error"].as_str().unwrap().contains("snapshot"));
    let docs=call(&s,json!([{"action":"open","url":format!("{}/docs",f.url)},{"action":"text","max_chars":80}]));ok(&docs);assert!(docs.to_string().contains("Install the local"));
    let timeout=call(&s,json!([{"action":"eval","js":"({done:true})"},{"action":"wait","text":"never appears","timeout_ms":150},{"action":"eval","js":"'must not run'"}]));assert_eq!(timeout["completed"].as_array().unwrap().len(),1);assert!(timeout["error"].as_str().unwrap().contains("timeout"));
    let cookie=call(&s,json!([{"action":"eval","js":"document.cookie='login=persisted; Max-Age=3600; Path=/'; document.cookie"}]));ok(&cookie);assert!(cookie.to_string().contains("login=persisted"));
    // Wait for actual idle shutdown, then exercise lazy restart with the same profile.
    std::thread::sleep(Duration::from_secs(4));
    let persisted=call(&s,json!([{"action":"open","url":f.url},{"action":"eval","js":"document.cookie"}]));ok(&persisted);assert!(persisted.to_string().contains("login=persisted"));
    drop(s);drop(service);
    std::thread::sleep(Duration::from_secs(3));
    // A new owner can acquire the profile: no Edge process retained its singleton lock.
    let service=f.service();let s=service.session(true);ok(&call(&s,json!([{"action":"open","url":f.url}])));drop(s);drop(service);
    std::thread::sleep(Duration::from_secs(3));
}
