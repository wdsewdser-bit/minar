use super::{cdp::AttachState, valid_url_with_policy, Browser, Result};
use base64::Engine;
use harness_store::Store;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub(crate) const MAX_SCREENSHOT_FILES: usize = 64;
pub(crate) const MAX_SCREENSHOT_BYTES: u64 = 64 * 1024 * 1024;

impl Browser {
    pub(super) fn set_session_context(
        &self,
        owner: u64,
        root: Option<&Path>,
        allowed_local: &HashSet<(String, u16)>,
    ) {
        let mut e = self.cdp.events.lock().unwrap();
        for p in self.pages.values().filter(|p| p.owner == owner) {
            if let Some(root) = root {
                e.roots.insert(p.sid.clone(), root.to_path_buf());
            } else {
                e.roots.remove(&p.sid);
            }
            if !allowed_local.is_empty() {
                e.local_allowed.insert(p.sid.clone(), allowed_local.clone());
            } else {
                e.local_allowed.remove(&p.sid);
            }
        }
    }
    pub(super) fn clear_session_root(&self, owner: u64) {
        let mut e = self.cdp.events.lock().unwrap();
        for p in self.pages.values().filter(|p| p.owner == owner) {
            e.roots.remove(&p.sid);
        }
    }
}

pub(super) struct Page {
    pub owner: u64,
    pub sid: String,
    pub refs: HashMap<String, (u64, i64)>,
    previous: HashMap<String, String>,
    previous_scope: String,
}
fn str_arg<'a>(s: &'a Value, k: &str) -> Result<&'a str> {
    s[k].as_str().ok_or_else(|| format!("Missing string: {k}"))
}
fn trim(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
impl Browser {
    pub(super) async fn attach(
        &mut self,
        owner: u64,
        id: String,
        allowed: &HashSet<String>,
        root: Option<&Path>,
        allowed_local: &HashSet<(String, u16)>,
    ) -> Result<()> {
        let sid = loop {
            let notified = self.cdp.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let state = {
                let e = self.cdp.events.lock().unwrap();
                (e.attached.get(&id).cloned(), e.closed)
            };
            match state {
                (Some((sid, _, AttachState::Ready)), _) => break sid,
                (Some((_, _, AttachState::Failed(err))), _) => {
                    return Err(format!("CDP target init failed for {id}: {err}"));
                }
                (_, true) => {
                    return Err("CDP connection closed while attaching target".into());
                }
                _ => {}
            }
            notified.await;
        };
        {
            let mut e = self.cdp.events.lock().unwrap();
            e.allowed.insert(sid.clone(), allowed.clone());
            if let Some(root) = root {
                e.roots.insert(sid.clone(), root.to_path_buf());
            } else {
                e.roots.remove(&sid);
            }
            if !allowed_local.is_empty() {
                e.local_allowed.insert(sid.clone(), allowed_local.clone());
            } else {
                e.local_allowed.remove(&sid);
            }
        }
        self.pages.insert(
            id,
            Page {
                owner,
                sid,
                refs: HashMap::new(),
                previous: HashMap::new(),
                previous_scope: String::new(),
            },
        );
        Ok(())
    }
    async fn popups(
        &mut self,
        owner: u64,
        allowed: &HashSet<String>,
        root: Option<&Path>,
        allowed_local: &HashSet<(String, u16)>,
    ) -> Result<Vec<String>> {
        let targets = self.cdp.call(None, "Target.getTargets", json!({})).await?;
        let mut found = Vec::new();
        for target in targets["targetInfos"].as_array().into_iter().flatten() {
            let Some(id) = target["targetId"].as_str() else {
                continue;
            };
            let opener = target["openerId"].as_str().unwrap_or("");
            if target["type"] == "page"
                && !self.pages.contains_key(id)
                && self.pages.get(opener).is_some_and(|p| p.owner == owner)
            {
                // New targets are attached and tracked; navigation to a new domain requires open().
                self.attach(owner, id.into(), allowed, root, allowed_local).await?;
                found.push(id.to_owned());
            }
        }
        Ok(found)
    }
    async fn eval(&self, sid: &str, js: &str) -> Result<Value> {
        let result = self
            .cdp
            .call(
                Some(sid),
                "Runtime.evaluate",
                json!({"expression":js,"returnByValue":true,"awaitPromise":true}),
            )
            .await?;
        if let Some(e) = result.get("exceptionDetails") {
            return Err(format!(
                "JavaScript exception: {}",
                trim(&e.to_string(), 2000)
            ));
        }
        let value = result["result"]
            .get("value")
            .cloned()
            .unwrap_or(Value::Null);
        if value.to_string().len() > 128 * 1024 {
            return Err("eval result exceeds 128 KiB; narrow your query".into());
        }
        Ok(value)
    }
    fn backend(&self, id: &str, reference: &str) -> Result<i64> {
        let p = &self.pages[id];
        let (epoch, backend) = p
            .refs
            .get(reference)
            .ok_or("Unknown or stale element number; run snapshot again")?;
        if *epoch != self.cdp.epoch(&p.sid) {
            return Err("Stale element number after navigation; run snapshot again".into());
        }
        Ok(*backend)
    }
    async fn object_call(
        &self,
        id: &str,
        reference: &str,
        function: &str,
        args: Value,
    ) -> Result<Value> {
        let backend = self.backend(id, reference)?;
        let sid = &self.pages[id].sid;
        let resolved = self
            .cdp
            .call(
                Some(sid),
                "DOM.resolveNode",
                json!({"backendNodeId":backend}),
            )
            .await?;
        let object = resolved["object"]["objectId"]
            .as_str()
            .ok_or("Element detached; run snapshot again")?;
        let result=self.cdp.call(Some(sid),"Runtime.callFunctionOn",json!({"objectId":object,"functionDeclaration":function,"arguments":args,"returnByValue":true,"awaitPromise":true,"userGesture":true})).await;
        let _ = self
            .cdp
            .call(
                Some(sid),
                "Runtime.releaseObject",
                json!({"objectId":object}),
            )
            .await;
        let result = result?;
        if result.get("exceptionDetails").is_some() {
            return Err(format!(
                "Element action failed: {}",
                trim(&result["exceptionDetails"].to_string(), 1000)
            ));
        }
        Ok(result["result"]["value"].clone())
    }
    async fn snapshot(&mut self, id: &str, step: &Value) -> Result<Value> {
        let sid = self.pages[id].sid.clone();
        let epoch = self.cdp.epoch(&sid);
        let tree = self
            .cdp
            .call(Some(&sid), "Accessibility.getFullAXTree", json!({}))
            .await?;
        let nodes = tree["nodes"]
            .as_array()
            .ok_or("Missing accessibility tree")?;
        let scope = step["scope"]
            .as_str()
            .map(|r| self.backend(id, r))
            .transpose()?;
        let mut scoped = HashSet::new();
        if let Some(backend) = scope {
            if let Some(root) = nodes
                .iter()
                .find(|n| n["backendDOMNodeId"].as_i64() == Some(backend))
            {
                let mut todo = vec![root["nodeId"].as_str().unwrap_or("").to_owned()];
                while let Some(n) = todo.pop() {
                    if !scoped.insert(n.clone()) {
                        continue;
                    }
                    if let Some(node) = nodes.iter().find(|v| v["nodeId"] == n) {
                        for c in node["childIds"].as_array().into_iter().flatten() {
                            if let Some(c) = c.as_str() {
                                todo.push(c.into());
                            }
                        }
                    }
                }
            }
        }
        let query = step["query"].as_str().map(str::to_lowercase);
        let offset = step["offset"].as_u64().unwrap_or(0) as usize;
        let limit = step["max_chars"].as_u64().unwrap_or(6000).clamp(128, 32000) as usize;
        let p = self.pages.get_mut(id).unwrap();
        let scope_key = format!("{:?}/{:?}", scope, query);
        if p.previous_scope != scope_key {
            p.previous.clear();
            p.previous_scope = scope_key;
        }
        if p.refs.values().any(|(e, _)| *e != epoch) {
            p.refs.clear();
            p.previous.clear();
        }
        let mut rows = Vec::new();
        let mut frames = false;
        for n in nodes {
            let role = n["role"]["value"].as_str().unwrap_or("");
            if matches!(role, "Iframe" | "iframe" | "IframePresentational") {
                frames = true;
            }
            let interactive = matches!(
                role,
                "button"
                    | "link"
                    | "textbox"
                    | "searchbox"
                    | "combobox"
                    | "listbox"
                    | "option"
                    | "checkbox"
                    | "radio"
                    | "switch"
                    | "slider"
                    | "spinbutton"
                    | "tab"
                    | "menuitem"
                    | "treeitem"
            ) || n["properties"].as_array().is_some_and(|props| {
                props
                    .iter()
                    .any(|v| v["name"] == "focusable" && v["value"]["value"] == true)
            });
            if n["ignored"] == true || role == "RootWebArea" || !(interactive || role == "heading")
            {
                continue;
            }
            if scope.is_some() && !scoped.contains(n["nodeId"].as_str().unwrap_or("")) {
                continue;
            }
            let name = n["name"]["value"].as_str().unwrap_or("");
            if query
                .as_ref()
                .is_some_and(|q| !name.to_lowercase().contains(q))
            {
                continue;
            }
            let Some(backend) = n["backendDOMNodeId"].as_i64() else {
                continue;
            };
            let reference =
                if let Some((r, _)) = p.refs.iter().find(|(_, v)| **v == (epoch, backend)) {
                    r.clone()
                } else {
                    let r = format!(
                        "e{}",
                        super::REFERENCE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    );
                    p.refs.insert(r.clone(), (epoch, backend));
                    r
                };
            let value = n["value"]["value"].as_str().unwrap_or("");
            let details = if value.is_empty() {
                String::new()
            } else {
                format!(" value={}", trim(value, 120))
            };
            let states = n["properties"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| {
                    v["name"].as_str().is_some_and(|k| {
                        matches!(
                            k,
                            "level" | "disabled" | "checked" | "expanded" | "selected"
                        )
                    })
                })
                .map(|v| {
                    format!(
                        " {}={}",
                        v["name"].as_str().unwrap_or(""),
                        v["value"]["value"]
                    )
                })
                .collect::<String>();
            rows.push((
                reference,
                format!("{role} {}{details}{states}", trim(name, 240)),
            ));
        }
        let total = rows.len();
        let mut used = 0;
        let mut selected = HashMap::new();
        let mut lines = Vec::new();
        let mut next = offset;
        for (reference, line) in rows.into_iter().skip(offset) {
            let full = trim(&format!("[{reference}] {line}"), limit.saturating_sub(1));
            let count = full.chars().count() + 1;
            if used + count > limit {
                break;
            }
            used += count;
            next += 1;
            selected.insert(reference.clone(), line.clone());
            if step["full"] == true || p.previous.get(&reference) != Some(&line) {
                lines.push(full);
            }
        }
        let removed: Vec<_> = if offset == 0 && next >= total {
            p.previous
                .keys()
                .filter(|k| !selected.contains_key(*k))
                .cloned()
                .collect()
        } else {
            vec![]
        };
        if offset == 0 && next >= total {
            p.previous = selected;
        } else {
            p.previous.extend(selected);
        }
        let title = self.eval(&sid, "document.title.slice(0,240)").await?;
        // Only read the top document AX tree. Explicitly disclose unread frames.
        let has_frames = self
            .eval(&sid, "document.querySelectorAll('iframe,frame').length > 0")
            .await?
            .as_bool()
            .unwrap_or(false);
        Ok(
            json!({"title":title,"changed":lines,"removed":removed,"total":total,"next_offset":if next<total {Some(next)}else{None},"unread_frames":frames||has_frames,"frame_note":if frames||has_frames {Some("有未读取的框架（第一版不读取跨域 iframe）")}else{None}}),
        )
    }
    pub(super) async fn step(
        &mut self,
        owner: u64,
        s: &Value,
        allowed: &HashSet<String>,
        root: Option<&Path>,
        allowed_local: &HashSet<(String, u16)>,
        store: Option<&Store>,
        images: &std::sync::Arc<std::sync::Mutex<Vec<harness_types::ToolImage>>>,
    ) -> Result<Value> {
        let action = str_arg(s, "action")?;
        if action == "show_window" {
            if self.pages.values().any(|p| p.owner != owner) {
                return Err("Cannot restart shared browser while other sessions own tabs".into());
            }
            let headed = s["visible"].as_bool().unwrap_or(true);
            if headed != self.headed {
                let targets = self.cdp.call(None, "Target.getTargets", json!({})).await?;
                let urls: Vec<String> = targets["targetInfos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|t| {
                        t["targetId"]
                            .as_str()
                            .is_some_and(|id| self.pages.contains_key(id))
                    })
                    .filter_map(|t| t["url"].as_str().map(str::to_owned))
                    .filter(|u| valid_url_with_policy(u, root, Some(allowed_local)).is_ok())
                    .collect();
                self.shutdown().await;
                if !self.process.terminate() {
                    return Err(
                        "Previous browser process tree did not exit; refusing to reuse its profile"
                            .into(),
                    );
                }
                // Process RAII must release the old job/profile before spawning the replacement.
                let profile = self.profile.clone();
                let replacement =
                    tokio::time::timeout(Duration::from_secs(6), Self::start(profile, headed, self.process.keeper()))
                        .await
                        .map_err(|_| "show_window startup phase timed out")??;
                *self = replacement;
                for url in urls {
                    let t = self
                        .cdp
                        .call(None, "Target.createTarget", json!({"url":"about:blank"}))
                        .await?;
                    let id = t["targetId"]
                        .as_str()
                        .ok_or("Missing restored tab")?
                        .to_owned();
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        self.attach(owner, id.clone(), allowed, root, allowed_local),
                    )
                    .await
                    .map_err(|_| "show_window attach phase timed out")??;
                    self.active.insert(owner, id.clone());
                    self.cdp
                        .call(
                            Some(&self.pages[&id].sid),
                            "Page.navigate",
                            json!({"url":url}),
                        )
                        .await?;
                }
            }
            return Ok(
                json!({"headed":headed,"references_invalidated":true,"tabs":self.active.get(&owner),"note":"show_window visible:false returns to headless after login"}),
            );
        }
        let id = if action == "open" && (s["new_tab"] == true || !self.active.contains_key(&owner))
        {
            let t = self
                .cdp
                .call(None, "Target.createTarget", json!({"url":"about:blank"}))
                .await?;
            let id = t["targetId"].as_str().ok_or("No target id")?.to_owned();
            self.attach(owner, id.clone(), allowed, root, allowed_local).await?;
            self.active.insert(owner, id.clone());
            id
        } else if let Some(id) = s["tab"].as_str() {
            if !self.pages.get(id).is_some_and(|p| p.owner == owner) {
                return Err("Tab does not belong to this session".into());
            }
            self.active.insert(owner, id.to_owned());
            id.to_owned()
        } else {
            self.active
                .get(&owner)
                .cloned()
                .ok_or("No tab; use open first")?
        };
        let sid = self
            .pages
            .get(&id)
            .ok_or("Tab closed; use open")?
            .sid
            .clone();
        {
            let mut e = self.cdp.events.lock().unwrap();
            e.allowed.insert(sid.clone(), allowed.clone());
            if let Some(root) = root {
                e.roots.insert(sid.clone(), root.to_path_buf());
            } else {
                e.roots.remove(&sid);
            }
            if !allowed_local.is_empty() {
                e.local_allowed.insert(sid.clone(), allowed_local.clone());
            } else {
                e.local_allowed.remove(&sid);
            }
        }
        let result = match action {
            "open" => {
                let url = str_arg(s, "url")?;
                valid_url_with_policy(url, root, Some(allowed_local))?;
                if super::domain(url).is_some_and(|d| !allowed.contains(&d)) {
                    return Err("Domain not approved".into());
                }
                self.pages.get_mut(&id).unwrap().refs.clear();
                self.pages.get_mut(&id).unwrap().previous.clear();
                let old = self.cdp.epoch(&sid);
                let nav = self
                    .cdp
                    .call(Some(&sid), "Page.navigate", json!({"url":url}))
                    .await?;
                if let Some(e) = nav["errorText"].as_str() {
                    return Err(e.into());
                }
                for _ in 0..200 {
                    if self.cdp.epoch(&sid) > old
                        && self.eval(&sid, "document.readyState !== 'loading'").await? == true
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                self.snapshot(&id, &json!({"full":true})).await?
            }
            "snapshot" | "find" => self.snapshot(&id, s).await?,
            "text" => {
                let offset = s["offset"].as_u64().unwrap_or(0);
                let max = s["max_chars"].as_u64().unwrap_or(6000).clamp(1, 32000);
                // Slice before transferring over CDP: large documentation pages remain readable.
                let body="const chars=Array.from(text||'');return {text:chars.slice(offset,offset+max).join(''),next_offset:offset+max<chars.length?offset+max:null}";
                if let Some(r) = s["element"].as_str() {
                    self.object_call(&id,r,&format!("function(offset,max){{const text=this.innerText||this.textContent;{body}}}"),json!([{"value":offset},{"value":max}])).await?
                } else {
                    self.eval(&sid,&format!("(()=>{{const offset={offset},max={max},text=document.body?document.body.innerText:'';{body}}})()")).await?
                }
            }
            "eval" => self.eval(&sid, str_arg(s, "js")?).await?,
            "click" | "type" | "select" | "press" => {
                let r = str_arg(s, "element")?;
                match action {
                    "click" => {
                        self.object_call(
                            &id,
                            r,
                            "function(){this.scrollIntoView({block:'center'});this.click()}",
                            json!([]),
                        )
                        .await?;
                    }
                    "type" => {
                        self.object_call(&id,r,"function(v){this.focus(); if(this.isContentEditable){this.textContent=v}else{let proto=this.tagName==='TEXTAREA'?HTMLTextAreaElement.prototype:HTMLInputElement.prototype;Object.getOwnPropertyDescriptor(proto,'value').set.call(this,v)}this.dispatchEvent(new Event('input',{bubbles:true}));this.dispatchEvent(new Event('change',{bubbles:true}))}",json!([{"value":str_arg(s,"text")?}])).await?;
                    }
                    "select" => {
                        self.object_call(&id,r,"function(v){this.value=v;this.dispatchEvent(new Event('input',{bubbles:true}));this.dispatchEvent(new Event('change',{bubbles:true}))}",json!([{"value":str_arg(s,"value")?}])).await?;
                    }
                    "press" => {
                        self.object_call(&id, r, "function(){this.focus()}", json!([]))
                            .await?;
                        let key = str_arg(s, "key")?;
                        let code=match key{"Enter"=>13,"Tab"=>9,"Escape"=>27,"Backspace"=>8,"ArrowDown"=>40,"ArrowUp"=>38," "=>32,_=>return Err("Unsupported key; use Enter/Tab/Escape/Backspace/ArrowDown/ArrowUp/space".into())};
                        for t in ["keyDown", "keyUp"] {
                            let mut p = json!({"type":t,"key":key,"windowsVirtualKeyCode":code});
                            if key == "Enter" && t == "keyDown" {
                                p["text"] = json!("\r");
                            }
                            self.cdp
                                .call(Some(&sid), "Input.dispatchKeyEvent", p)
                                .await?;
                        }
                    }
                    _ => unreachable!(),
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
                self.snapshot(&id, &json!({})).await?
            }
            "wait" => {
                let millis = s["ms"].as_u64().unwrap_or(0).min(7500);
                if millis > 0 {
                    tokio::time::sleep(Duration::from_millis(millis)).await;
                }
                if let Some(r) = s["element"].as_str() {
                    loop {
                        if self.object_call(&id,r,"function(){return this.isConnected && this.getClientRects().length>0}",json!([])).await?==true{break;}
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                }
                if let Some(text) = s["text"].as_str() {
                    let query = serde_json::to_string(text).unwrap();
                    loop {
                        if self
                            .eval(&sid, &format!("document.body.innerText.includes({query})"))
                            .await?
                            == true
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                }
                self.snapshot(&id, &json!({})).await?
            }
            "screenshot" => self.screenshot(&id, s, store, images).await?,
            "console" | "network" => {
                let enabled = s["enabled"].as_bool().unwrap_or(true);
                if action == "network" {
                    self.cdp
                        .call(
                            Some(&sid),
                            if enabled {
                                "Network.enable"
                            } else {
                                "Network.disable"
                            },
                            json!({}),
                        )
                        .await?;
                }
                let mut e = self.cdp.events.lock().unwrap();
                let map = if action == "console" {
                    &mut e.console
                } else {
                    &mut e.network
                };
                let entries = if enabled {
                    map.entry(sid.clone())
                        .or_default()
                        .drain(..)
                        .collect::<Vec<_>>()
                } else {
                    map.remove(&sid);
                    vec![]
                };
                json!({"enabled":enabled,"entries":entries})
            }
            _ => return Err(format!("Unknown browser action: {action}")),
        };
        let popups = self.popups(owner, allowed, root, allowed_local).await?;
        Ok(json!({"tab":id,"data":result,"new_tabs":popups}))
    }
    async fn screenshot(&self, id: &str, s: &Value, store: Option<&Store>, images:&std::sync::Arc<std::sync::Mutex<Vec<harness_types::ToolImage>>>) -> Result<Value> {
        let sid = &self.pages[id].sid;
        let scope = s["scope"].as_str().unwrap_or("viewport");
        let rect=match scope{
            "full"=>{let m=self.cdp.call(Some(sid),"Page.getLayoutMetrics",json!({})).await?;m["cssContentSize"].clone()}
            "viewport"=>self.eval(sid,"({x:scrollX,y:scrollY,width:innerWidth,height:innerHeight})").await?,
            "element"=>self.object_call(id,str_arg(s,"element")?,"function(){let r=this.getBoundingClientRect();return {x:r.x+scrollX,y:r.y+scrollY,width:r.width,height:r.height}}",json!([])).await?,
            _=>return Err("screenshot scope: full, viewport or element".into()),
        };
        let w = rect["width"].as_f64().unwrap_or(0.0);
        let h = rect["height"].as_f64().unwrap_or(0.0);
        if w <= 0.0 || h <= 0.0 || w * h > 100_000_000.0 {
            return Err("Invalid/oversized screenshot region".into());
        }
        let max = s["max_width"].as_u64().unwrap_or(1280).clamp(64, 4096) as f64;
        let format = s["format"].as_str().unwrap_or("jpeg");
        if !matches!(format, "jpeg" | "png") {
            return Err("screenshot format: jpeg or png".into());
        }
        let scale = (max / w).min(1.0);
        let mut params = json!({"format":format,"captureBeyondViewport":true,"clip":{"x":rect["x"],"y":rect["y"],"width":w,"height":h,"scale":scale}});
        if format == "jpeg" {
            params["quality"] = json!(80);
        }
        let captured = self
            .cdp
            .call(Some(sid), "Page.captureScreenshot", params)
            .await?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(captured["data"].as_str().ok_or("No screenshot data")?)
            .map_err(|e| e.to_string())?;
        let hash = blake3::hash(&bytes).to_hex().to_string();
        let directory = self.profile.join("screenshots");
        std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let path = directory.join(format!(
            "{hash}.{}",
            if format == "jpeg" { "jpg" } else { "png" }
        ));
        std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
        prune_screenshots_dir(&directory, MAX_SCREENSHOT_FILES, MAX_SCREENSHOT_BYTES, Some(&path));
        let blob = store
            .map(|store| {
                store
                    .put_blob(&bytes, format!("image/{format}"))
                    .map_err(|e| e.to_string())
            })
            .transpose()?;
        let (width, height) = image_dimensions(&bytes).ok_or("Invalid screenshot dimensions")?;
        if let Some(blob)=blob.as_ref(){images.lock().unwrap().push(harness_types::ToolImage{blob:blob.clone(),path:path.to_string_lossy().into_owned(),width,height});}
        Ok(
            json!({"path":path,"width":width,"height":height,"blob":blob,"media_type":format!("image/{format}"),"note":"Screenshot saved. Image is delivered separately when the selected backend supports vision; otherwise a model-invisible placeholder is returned. No base64 is included."}),
        )
    }
}
pub(crate) fn prune_screenshots_dir(
    directory: &Path,
    max_files: usize,
    max_bytes: u64,
    protect: Option<&Path>,
) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total_bytes: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.file_type().is_symlink() {
            continue;
        }
        let len = meta.len();
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(len);
        files.push((path, len, mtime));
    }
    if files.len() <= max_files && total_bytes <= max_bytes {
        return;
    }
    // Sort oldest mtime first; tie-break by path for determinism.
    files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    let mut remaining_count = files.len();
    for (path, len, _) in files {
        if remaining_count <= max_files && total_bytes <= max_bytes {
            break;
        }
        if protect.is_some_and(|p| p == path.as_path()) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            remaining_count = remaining_count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

pub fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() >= 24 {
        return Some((
            u32::from_be_bytes(bytes[16..20].try_into().ok()?),
            u32::from_be_bytes(bytes[20..24].try_into().ok()?),
        ));
    }
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut i = 2;
    while i + 9 < bytes.len() {
        if bytes[i] != 0xff {
            return None;
        }
        let marker = bytes[i + 1];
        let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        if len < 2 || i + 2 + len > bytes.len() {
            return None;
        }
        if matches!(marker,0xc0..=0xc3|0xc5..=0xc7|0xc9..=0xcb|0xcd..=0xcf) {
            return Some((
                u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as u32,
                u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32,
            ));
        }
        i += 2 + len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn prune_screenshots_dir_evicts_oldest_by_count_and_total_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let shots = dir.path().join("screenshots");
        std::fs::create_dir_all(&shots).unwrap();

        let mut paths = Vec::new();
        for i in 0..5u64 {
            let p = shots.join(format!("shot-{i}.png"));
            std::fs::write(&p, vec![b'a'; 100]).unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            f.set_modified(UNIX_EPOCH + Duration::from_secs(1_000 + i * 10))
                .unwrap();
            paths.push(p);
        }

        // Count cap: keep 3 newest (indices 2, 3, 4), prune oldest (0, 1).
        prune_screenshots_dir(&shots, 3, u64::MAX, Some(&paths[4]));
        assert!(!paths[0].exists());
        assert!(!paths[1].exists());
        assert!(paths[2].exists());
        assert!(paths[3].exists());
        assert!(paths[4].exists());

        // Byte cap: 150 bytes leaves only the newest protected file (100 bytes).
        prune_screenshots_dir(&shots, 10, 150, Some(&paths[4]));
        assert!(!paths[2].exists());
        assert!(!paths[3].exists());
        assert!(paths[4].exists());

        // Protected file is never deleted even if it alone exceeds max_bytes.
        prune_screenshots_dir(&shots, 0, 10, Some(&paths[4]));
        assert!(paths[4].exists());
    }

    #[test]
    fn show_window_policy_preserves_workspace_file_urls() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let inside_file = ws.path().join("report.html");
        let outside_file = outside.path().join("secret.html");
        std::fs::write(&inside_file, "<h1>ok</h1>").unwrap();
        std::fs::write(&outside_file, "<h1>no</h1>").unwrap();

        let inside_url = url::Url::from_file_path(&inside_file).unwrap().to_string();
        let outside_url = url::Url::from_file_path(&outside_file).unwrap().to_string();
        let empty = HashSet::new();
        assert!(valid_url_with_policy(&inside_url, Some(ws.path()), Some(&empty)).is_ok());
        assert!(valid_url_with_policy(&outside_url, Some(ws.path()), Some(&empty)).is_err());
        assert!(valid_url_with_policy(&inside_url, None, Some(&empty)).is_err());
    }
}
