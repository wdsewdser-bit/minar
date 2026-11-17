use std::collections::{HashMap, HashSet};
use std::time::Duration;
use base64::Engine;
use serde_json::{json,Value};
use harness_store::Store;
use super::{Browser,Result,valid_url};

pub(super) struct Page {
    pub owner:u64,
    pub sid:String,
    pub refs:HashMap<String,(u64,i64)>,
    serial:u64,
    previous:HashMap<String,String>,
}
fn str_arg<'a>(s:&'a Value,k:&str)->Result<&'a str>{s[k].as_str().ok_or_else(||format!("Missing string: {k}"))}
fn trim(s:&str,n:usize)->String{s.chars().take(n).collect()}
impl Browser {
    async fn attach(&mut self,owner:u64,id:String,allowed:&HashSet<String>)->Result<()> {
        let attached=self.cdp.call(None,"Target.attachToTarget",json!({"targetId":id,"flatten":true})).await?;
        let sid=attached["sessionId"].as_str().ok_or("No CDP session")?.to_owned();
        self.cdp.events.lock().unwrap().allowed.insert(sid.clone(),allowed.clone());
        self.cdp.call(Some(&sid),"Page.enable",json!({})).await?;
        self.cdp.call(Some(&sid),"Runtime.enable",json!({})).await?;
        self.cdp.call(Some(&sid),"Accessibility.enable",json!({})).await?;
        self.cdp.call(Some(&sid),"Fetch.enable",json!({"patterns":[{"urlPattern":"*","requestStage":"Request"}]})).await?;
        self.pages.insert(id,Page {owner,sid,refs:HashMap::new(),serial:0,previous:HashMap::new()});
        Ok(())
    }
    async fn popups(&mut self,owner:u64,allowed:&HashSet<String>)->Result<Vec<String>> {
        let targets=self.cdp.call(None,"Target.getTargets",json!({})).await?;
        let mut found=Vec::new();
        for target in targets["targetInfos"].as_array().into_iter().flatten() {
            let Some(id)=target["targetId"].as_str() else {continue;};
            let opener=target["openerId"].as_str().unwrap_or("");
            if target["type"]=="page" && !self.pages.contains_key(id) && self.pages.get(opener).is_some_and(|p|p.owner==owner) {
                // New targets are attached and tracked; navigation to a new domain requires open().
                self.attach(owner,id.into(),allowed).await?;
                found.push(id.to_owned());
            }
        }
        Ok(found)
    }
    async fn eval(&self,sid:&str,js:&str)->Result<Value> {
        let result=self.cdp.call(Some(sid),"Runtime.evaluate",json!({"expression":js,"returnByValue":true,"awaitPromise":true})).await?;
        if let Some(e)=result.get("exceptionDetails"){return Err(format!("JavaScript exception: {}",trim(&e.to_string(),2000)));}
        let value=result["result"].get("value").cloned().unwrap_or(Value::Null);
        if value.to_string().len()>128*1024 {return Err("eval result exceeds 128 KiB; narrow your query".into());}
        Ok(value)
    }
    fn backend(&self,id:&str,reference:&str)->Result<i64>{
        let p=&self.pages[id];
        let (epoch,backend)=p.refs.get(reference).ok_or("Unknown or stale element number; run snapshot again")?;
        if *epoch!=self.cdp.epoch(&p.sid){return Err("Stale element number after navigation; run snapshot again".into());}
        Ok(*backend)
    }
    async fn object_call(&self,id:&str,reference:&str,function:&str,args:Value)->Result<Value>{
        let backend=self.backend(id,reference)?;
        let sid=&self.pages[id].sid;
        let resolved=self.cdp.call(Some(sid),"DOM.resolveNode",json!({"backendNodeId":backend})).await?;
        let object=resolved["object"]["objectId"].as_str().ok_or("Element detached; run snapshot again")?;
        let result=self.cdp.call(Some(sid),"Runtime.callFunctionOn",json!({"objectId":object,"functionDeclaration":function,"arguments":args,"returnByValue":true,"awaitPromise":true,"userGesture":true})).await;
        let _=self.cdp.call(Some(sid),"Runtime.releaseObject",json!({"objectId":object})).await;
        let result=result?;
        if result.get("exceptionDetails").is_some(){return Err(format!("Element action failed: {}",trim(&result["exceptionDetails"].to_string(),1000)));}
        Ok(result["result"]["value"].clone())
    }
    async fn snapshot(&mut self,id:&str,step:&Value)->Result<Value>{
        let sid=self.pages[id].sid.clone();
        let epoch=self.cdp.epoch(&sid);
        let tree=self.cdp.call(Some(&sid),"Accessibility.getFullAXTree",json!({})).await?;
        let nodes=tree["nodes"].as_array().ok_or("Missing accessibility tree")?;
        let scope=step["scope"].as_str().map(|r|self.backend(id,r)).transpose()?;
        let mut scoped=HashSet::new();
        if let Some(backend)=scope {
            if let Some(root)=nodes.iter().find(|n|n["backendDOMNodeId"].as_i64()==Some(backend)){
                let mut todo=vec![root["nodeId"].as_str().unwrap_or("").to_owned()];
                while let Some(n)=todo.pop(){if !scoped.insert(n.clone()){continue;} if let Some(node)=nodes.iter().find(|v|v["nodeId"]==n){for c in node["childIds"].as_array().into_iter().flatten(){if let Some(c)=c.as_str(){todo.push(c.into());}}}}
            }
        }
        let query=step["query"].as_str().map(str::to_lowercase);
        let offset=step["offset"].as_u64().unwrap_or(0) as usize;
        let limit=step["max_chars"].as_u64().unwrap_or(6000).clamp(128,32000) as usize;
        let p=self.pages.get_mut(id).unwrap();
        if p.refs.values().any(|(e,_)|*e!=epoch){p.refs.clear();p.previous.clear();}
        let mut rows=Vec::new();
        let mut frames=false;
        for n in nodes {
            let role=n["role"]["value"].as_str().unwrap_or("");
            if matches!(role,"Iframe"|"iframe"|"IframePresentational"){frames=true;}
            let interactive=matches!(role,"button"|"link"|"textbox"|"searchbox"|"combobox"|"listbox"|"option"|"checkbox"|"radio"|"switch"|"slider"|"spinbutton"|"tab"|"menuitem"|"treeitem") || n["properties"].as_array().is_some_and(|props|props.iter().any(|v|v["name"]=="focusable" && v["value"]["value"]==true));
            if n["ignored"]==true || !(interactive || role=="heading") {continue;}
            if scope.is_some() && !scoped.contains(n["nodeId"].as_str().unwrap_or("")){continue;}
            let name=n["name"]["value"].as_str().unwrap_or("");
            if query.as_ref().is_some_and(|q|!name.to_lowercase().contains(q)){continue;}
            let Some(backend)=n["backendDOMNodeId"].as_i64() else {continue;};
            let reference=if let Some((r,_))=p.refs.iter().find(|(_,v)|**v==(epoch,backend)){r.clone()}else{p.serial+=1;let r=format!("e{}",p.serial);p.refs.insert(r.clone(),(epoch,backend));r};
            let value=n["value"]["value"].as_str().unwrap_or("");
            let details=if value.is_empty(){String::new()}else{format!(" value={}",trim(value,120))};
            rows.push((reference,format!("{role} {}{details}",trim(name,240))));
        }
        let total=rows.len();
        let mut used=0;let mut selected=HashMap::new();let mut lines=Vec::new();let mut next=offset;
        for (reference,line) in rows.into_iter().skip(offset){let full=format!("[{reference}] {line}");let count=full.chars().count()+1;if used+count>limit && !lines.is_empty(){break;}used+=count;next+=1;selected.insert(reference.clone(),line.clone());if step["full"]==true || p.previous.get(&reference)!=Some(&line){lines.push(full);}}
        let removed:Vec<_>=if offset==0 && next>=total {p.previous.keys().filter(|k|!selected.contains_key(*k)).cloned().collect()}else{vec![]};
        if offset==0 && next>=total {p.previous=selected;} else {p.previous.extend(selected);}
        let title=self.eval(&sid,"document.title").await?;
        // Only read the top document AX tree. Explicitly disclose unread frames.
        let has_frames=self.eval(&sid,"document.querySelectorAll('iframe,frame').length > 0").await?.as_bool().unwrap_or(false);
        Ok(json!({"title":title,"changed":lines,"removed":removed,"total":total,"next_offset":if next<total {Some(next)}else{None},"unread_frames":frames||has_frames,"frame_note":if frames||has_frames {Some("有未读取的框架（第一版不读取跨域 iframe）")}else{None}}))
    }
    pub(super) async fn step(&mut self,owner:u64,s:&Value,allowed:&HashSet<String>,store:Option<&Store>)->Result<Value>{
        let action=str_arg(s,"action")?;
        if action=="show_window" {
            if self.pages.values().any(|p|p.owner!=owner){return Err("Cannot restart shared browser while other sessions own tabs".into());}
            let headed=s["visible"].as_bool().unwrap_or(true);
            if headed!=self.headed {
                self.shutdown().await;
                // Process RAII must release the old job/profile before spawning the replacement.
                let profile=self.profile.clone();
                let replacement=Self::start(profile,headed).await?;
                *self=replacement;
            }
            return Ok(json!({"headed":headed,"references_invalidated":true,"note":"Use open to restore tabs; show_window visible:false returns to headless after login"}));
        }
        let id=if action=="open" && (s["new_tab"]==true || !self.active.contains_key(&owner)){
            let t=self.cdp.call(None,"Target.createTarget",json!({"url":"about:blank"})).await?;
            let id=t["targetId"].as_str().ok_or("No target id")?.to_owned();
            self.attach(owner,id.clone(),allowed).await?;self.active.insert(owner,id.clone());id
        }else if let Some(id)=s["tab"].as_str(){
            if !self.pages.get(id).is_some_and(|p|p.owner==owner){return Err("Tab does not belong to this session".into());}
            self.active.insert(owner,id.to_owned());id.to_owned()
        }else{self.active.get(&owner).cloned().ok_or("No tab; use open first")?};
        let sid=self.pages.get(&id).ok_or("Tab closed; use open")?.sid.clone();
        self.cdp.events.lock().unwrap().allowed.insert(sid.clone(),allowed.clone());
        let result=match action {
            "open"=>{
                let url=str_arg(s,"url")?;valid_url(url)?;
                if super::domain(url).is_some_and(|d|!allowed.contains(&d)){return Err("Domain not approved".into());}
                self.pages.get_mut(&id).unwrap().refs.clear();self.pages.get_mut(&id).unwrap().previous.clear();
                let old=self.cdp.epoch(&sid);
                let nav=self.cdp.call(Some(&sid),"Page.navigate",json!({"url":url})).await?;
                if let Some(e)=nav["errorText"].as_str(){return Err(e.into());}
                for _ in 0..200 {
                    if self.cdp.epoch(&sid)>old && self.eval(&sid,"document.readyState !== 'loading'").await?==true {break;}
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                self.snapshot(&id,&json!({"full":true})).await?
            }
            "snapshot"|"find"=>self.snapshot(&id,s).await?,
            "text"=>{
                let text=if let Some(r)=s["element"].as_str(){self.object_call(&id,r,"function(){return this.innerText || this.textContent}",json!([])).await?}else{self.eval(&sid,"document.body ? document.body.innerText : ''").await?};
                let text=text.as_str().unwrap_or("");let offset=s["offset"].as_u64().unwrap_or(0) as usize;let max=s["max_chars"].as_u64().unwrap_or(6000).clamp(1,32000) as usize;
                let total=text.chars().count();Ok::<_,String>(json!({"text":text.chars().skip(offset).take(max).collect::<String>(),"next_offset":if offset+max<total{Some(offset+max)}else{None}}))?
            }
            "eval"=>self.eval(&sid,str_arg(s,"js")?).await?,
            "click"|"type"|"select"|"press"=>{
                let r=str_arg(s,"element")?;
                match action {
                    "click"=>{self.object_call(&id,r,"function(){this.scrollIntoView({block:'center'});this.click()}",json!([])).await?;}
                    "type"=>{self.object_call(&id,r,"function(v){this.focus(); if(this.isContentEditable){this.textContent=v}else{let proto=this.tagName==='TEXTAREA'?HTMLTextAreaElement.prototype:HTMLInputElement.prototype;Object.getOwnPropertyDescriptor(proto,'value').set.call(this,v)}this.dispatchEvent(new Event('input',{bubbles:true}));this.dispatchEvent(new Event('change',{bubbles:true}))}",json!([{"value":str_arg(s,"text")?}])).await?;}
                    "select"=>{self.object_call(&id,r,"function(v){this.value=v;this.dispatchEvent(new Event('input',{bubbles:true}));this.dispatchEvent(new Event('change',{bubbles:true}))}",json!([{"value":str_arg(s,"value")?}])).await?;}
                    "press"=>{
                        self.object_call(&id,r,"function(){this.focus()}",json!([])).await?;
                        let key=str_arg(s,"key")?;let code=match key{"Enter"=>13,"Tab"=>9,"Escape"=>27,"Backspace"=>8,"ArrowDown"=>40,"ArrowUp"=>38," "=>32,_=>return Err("Unsupported key; use Enter/Tab/Escape/Backspace/ArrowDown/ArrowUp/space".into())};
                        for t in ["keyDown","keyUp"]{let mut p=json!({"type":t,"key":key,"windowsVirtualKeyCode":code});if key=="Enter" && t=="keyDown"{p["text"]=json!("\r");}self.cdp.call(Some(&sid),"Input.dispatchKeyEvent",p).await?;}
                    }
                    _=>unreachable!()
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
                self.snapshot(&id,&json!({})).await?
            }
            "wait"=>{
                let millis=s["ms"].as_u64().unwrap_or(0).min(7500);
                if millis>0{tokio::time::sleep(Duration::from_millis(millis)).await;}
                if let Some(r)=s["element"].as_str(){self.backend(&id,r)?;}
                if let Some(text)=s["text"].as_str(){let query=serde_json::to_string(text).unwrap();loop{if self.eval(&sid,&format!("document.body.innerText.includes({query})")).await?==true{break;}tokio::time::sleep(Duration::from_millis(30)).await;}}
                self.snapshot(&id,&json!({})).await?
            }
            "screenshot"=>self.screenshot(&id,s,store).await?,
            "console"|"network"=>{
                let enabled=s["enabled"].as_bool().unwrap_or(true);
                if action=="network"{self.cdp.call(Some(&sid),if enabled{"Network.enable"}else{"Network.disable"},json!({})).await?;}
                let mut e=self.cdp.events.lock().unwrap();let map=if action=="console"{&mut e.console}else{&mut e.network};
                let entries=if enabled{map.entry(sid.clone()).or_default().drain(..).collect::<Vec<_>>()}else{map.remove(&sid);vec![]};
                json!({"enabled":enabled,"entries":entries})
            }
            _=>return Err(format!("Unknown browser action: {action}")),
        };
        let popups=self.popups(owner,allowed).await?;
        Ok(json!({"tab":id,"data":result,"new_tabs":popups}))
    }
    async fn screenshot(&self,id:&str,s:&Value,store:Option<&Store>)->Result<Value>{
        let sid=&self.pages[id].sid;
        let scope=s["scope"].as_str().unwrap_or("viewport");
        let rect=match scope{
            "full"=>{let m=self.cdp.call(Some(sid),"Page.getLayoutMetrics",json!({})).await?;m["cssContentSize"].clone()}
            "viewport"=>self.eval(sid,"({x:scrollX,y:scrollY,width:innerWidth,height:innerHeight})").await?,
            "element"=>self.object_call(id,str_arg(s,"element")?,"function(){let r=this.getBoundingClientRect();return {x:r.x+scrollX,y:r.y+scrollY,width:r.width,height:r.height}}",json!([])).await?,
            _=>return Err("screenshot scope: full, viewport or element".into()),
        };
        let w=rect["width"].as_f64().unwrap_or(0.0);let h=rect["height"].as_f64().unwrap_or(0.0);
        if w<=0.0 || h<=0.0 || w*h>100_000_000.0{return Err("Invalid/oversized screenshot region".into());}
        let max=s["max_width"].as_u64().unwrap_or(1280).clamp(64,4096) as f64;
        let format=s["format"].as_str().unwrap_or("jpeg");if !matches!(format,"jpeg"|"png"){return Err("screenshot format: jpeg or png".into());}
        let scale=(max/w).min(1.0);
        let mut params=json!({"format":format,"captureBeyondViewport":true,"clip":{"x":rect["x"],"y":rect["y"],"width":w,"height":h,"scale":scale}});
        if format=="jpeg"{params["quality"]=json!(80);}
        let captured=self.cdp.call(Some(sid),"Page.captureScreenshot",params).await?;
        let bytes=base64::engine::general_purpose::STANDARD.decode(captured["data"].as_str().ok_or("No screenshot data")?).map_err(|e|e.to_string())?;
        let hash=blake3::hash(&bytes).to_hex().to_string();
        let directory=self.profile.join("screenshots");std::fs::create_dir_all(&directory).map_err(|e|e.to_string())?;
        let path=directory.join(format!("{hash}.{}",if format=="jpeg"{"jpg"}else{"png"}));std::fs::write(&path,&bytes).map_err(|e|e.to_string())?;
        let blob=store.map(|store|store.put_blob(&bytes,format!("image/{format}")).map_err(|e|e.to_string())).transpose()?;
        let (width,height)=image_dimensions(&bytes).ok_or("Invalid screenshot dimensions")?;
        Ok(json!({"path":path,"width":width,"height":height,"blob":blob,"media_type":format!("image/{format}"),"model_visible":false,"note":"Saved image; current string-only tool result cannot deliver vision blocks. No base64 is included."}))
    }
}
pub fn image_dimensions(bytes:&[u8])->Option<(u32,u32)>{
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len()>=24{return Some((u32::from_be_bytes(bytes[16..20].try_into().ok()?),u32::from_be_bytes(bytes[20..24].try_into().ok()?)));}
    if !bytes.starts_with(&[0xff,0xd8]){return None;}
    let mut i=2;while i+9<bytes.len(){if bytes[i]!=0xff{return None;}let marker=bytes[i+1];let len=u16::from_be_bytes([bytes[i+2],bytes[i+3]]) as usize;if len<2 || i+2+len>bytes.len(){return None;}if matches!(marker,0xc0..=0xc3|0xc5..=0xc7|0xc9..=0xcb|0xcd..=0xcf){return Some((u16::from_be_bytes([bytes[i+7],bytes[i+8]]) as u32,u16::from_be_bytes([bytes[i+5],bytes[i+6]]) as u32));}i+=2+len;}None
}
