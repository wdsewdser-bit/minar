//! 供应商管理持久化与运行时检测 / Persistent provider management and runtime health checks.
use std::{collections::BTreeMap, path::PathBuf, sync::{Arc,Mutex}};
use harness_providers::catalog::{ProviderConfig,assemble,inspect_with_clock_options};
use serde_json::{json,Value};
use crate::{auth::Device, runtime_bridge::{ProviderEntry,ProviderRegistry}, Error,Result};

#[derive(Default)]
pub struct Catalog {
    specs:Mutex<BTreeMap<String,ProviderConfig>>,
    states:Mutex<BTreeMap<String,Value>>,
    pub(crate) path:Mutex<Option<PathBuf>>,
    pub(crate) save_lock:Mutex<()>,
    auth_failures:Mutex<BTreeMap<String,Value>>,
}
impl ProviderRegistry {
    pub(crate) fn delete_catalog_provider(&self,id:&str)->Result<()> {
        if id=="chatgpt" { return Err(Error::rpc(-32019,"BUILTIN_CHATGPT_PROVIDER_USE_CHATGPT_LOGOUT")); }
        let _save=self.catalog.save_lock.lock().unwrap();
        let mut specs=self.catalog.specs.lock().unwrap();
        let p=specs.get(id).cloned().ok_or_else(Error::not_found)?;
        // References and selections are deliberately retained; a tombstone prevents fallback.
        let path=self.catalog.path.lock().unwrap().clone().ok_or_else(Error::internal)?;
        let mut value:Value=serde_json::from_slice(&std::fs::read(&path).map_err(|_|Error::internal())?)?;
        value["providers"]=json!(specs.values().filter(|p|p.id!=id && p.id!="chatgpt").collect::<Vec<_>>());
        let tmp=path.with_extension("json.provider-delete-tmp");
        std::fs::write(&tmp,serde_json::to_vec_pretty(&value)?).map_err(|_|Error::internal())?;
        // Remove stored user credentials, not any upstream OAuth account/subscription login.
        if !p.api_key_env.is_empty() && !specs.values().any(|other|other.id!=id && other.api_key_env==p.api_key_env) {
            harness_providers::catalog::delete_user_key(&p.api_key_env).map_err(|_|Error::rpc(-32000,"KEY_DELETE_FAILED"))?;
        }
        let key=format!("provider_deleted:{id}");let auth_key=format!("provider_auth:{id}");
        self.store().ok_or_else(Error::internal)?.write_with(move|tx,_|{tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES(?1,'true')",[key])?;tx.execute("DELETE FROM meta WHERE key=?1",[auth_key])?;Ok(())})?;
        std::fs::rename(&tmp,&path).map_err(|_|Error::internal())?;
        specs.remove(id);self.catalog.states.lock().unwrap().remove(id);self.catalog.auth_failures.lock().unwrap().remove(id);
        Ok(())
    }

    pub fn configure_catalog(&self,path:PathBuf,mut specs:Vec<ProviderConfig>){
        specs.retain(|p| p.id != "chatgpt");
        specs.push(ProviderConfig { id:"chatgpt".into(), kind:"chatgpt".into(), base_url:harness_providers::chatgpt::native::BASE_URL.into(), api_key_env:String::new(), models:vec![] });
        *self.catalog.path.lock().unwrap()=Some(path);
        *self.catalog.specs.lock().unwrap()=specs.into_iter().map(|p|(p.id.clone(),p)).collect();
    }
    pub(crate) fn runtime_model_ids(&self,id:&str,kind:&str,configured:&[String],discovered:&[String])->Vec<String> {
        let _=kind; // Configured and already-used models survive incomplete discovery for every provider.
        let mut ids:std::collections::BTreeSet<String>=configured.iter().chain(discovered).cloned().collect();
        if let Some(store)=self.store() {
            if let Ok(saved)=store.read_with(|c|{
                let mut q=c.prepare("SELECT model_id FROM session WHERE backend_id=?1 UNION SELECT substr(json_extract(settings_json,'$.explicit_model'),length(?1)+2) FROM session WHERE substr(json_extract(settings_json,'$.explicit_model'),1,length(?1)+1)=?1||'/' UNION SELECT primary_model_id FROM tier_binding WHERE primary_provider_id=?1 UNION SELECT fallback_model_id FROM tier_binding WHERE fallback_provider_id=?1")?;
                let rows=q.query_map([id],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;Ok(rows)
            }) {ids.extend(saved.into_iter().filter(|s|!s.is_empty()));}
        }
        ids.into_iter().collect()
    }

    #[cfg(test)]
    pub(crate) fn set_test_availability(&self,id:&str,available:bool){self.catalog.states.lock().unwrap().insert(id.into(),json!({"available":available}));}

    pub(crate) fn thinking_capability(&self,provider:&str,model:&str)->Option<Value> {self.catalog.states.lock().ok()?.get(provider)?.get("thinking_capabilities")?.get(model).cloned()}
    pub fn catalog_available(&self,id:&str)->Option<bool>{self.catalog.states.lock().unwrap().get(id).and_then(|v|v["available"].as_bool())}
    pub fn catalog_list(&self)->Value {
        let specs=self.catalog.specs.lock().unwrap();let states=self.catalog.states.lock().unwrap();
        json!({"items": specs.values().filter(|p|p.id!="chatgpt").chain(specs.values().filter(|p|p.id=="chatgpt")).map(|p|states.get(&p.id).cloned().unwrap_or_else(||json!({"provider_id":p.id,"kind":p.kind,"base_url":p.base_url,"api_key_env":p.api_key_env,"models":p.models,"available":false,"reason":"检测中 / Checking","checked_at_ms":null,"models_source":"fallback","models_supplemental":p.models.iter().filter(|id|p.kind.starts_with("claude") && harness_providers::catalog::CLAUDE_KNOWN_AVAILABLE.contains(&id.as_str())).collect::<Vec<_>>()}))).collect::<Vec<_>>()})
    }
    pub(crate) fn persist_provider_models(&self, id: &str, models: &[String]) -> Result<()> {
        let _save = self.catalog.save_lock.lock().unwrap();
        let mut specs = self.catalog.specs.lock().unwrap();
        if let Some(spec) = specs.get_mut(id) {
            spec.models = models.to_vec();
        }
        let path = self.catalog.path.lock().unwrap().clone();
        if let Some(path) = path.filter(|p| p.is_file()) {
            let mut value: Value = serde_json::from_slice(&std::fs::read(&path).map_err(|_| Error::internal())?)?;
            value["providers"] = json!(specs.values().filter(|p| p.id != "chatgpt").collect::<Vec<_>>());
            let tmp = path.with_extension("json.provider-models-tmp");
            std::fs::write(&tmp, serde_json::to_string_pretty(&value)?).map_err(|_| Error::internal())?;
            std::fs::rename(&tmp, &path).map_err(|_| Error::internal())?;
        }
        Ok(())
    }

    pub(crate) async fn refresh_claude_catalog(&self) {
        let ids: Vec<_> = self.catalog.specs.lock().unwrap().values().filter(|p|p.kind.starts_with("claude")).map(|p|p.id.clone()).collect();
        for id in ids { let _ = self.check_provider(&id).await; }
    }

    pub async fn check_provider(&self,id:&str)->Result<Value> {
        self.check_provider_inner(id, false).await
    }

    async fn check_provider_inner(&self,id:&str, recheck: bool)->Result<Value> {
        let mut p=self.catalog.specs.lock().unwrap().get(id).cloned().ok_or_else(Error::not_found)?;
        if p.kind == "chatgpt" { return Ok(self.check_chatgpt().await); }
        let channel = self.claude_bridge().map(|bridge| bridge.channel()).unwrap_or_default();
        let mut state = inspect_with_clock_options(&p, self.clock.as_ref(), recheck, channel).await;
        if p.kind.starts_with("claude") && self.claude_bridge().is_some_and(|bridge| bridge.channel()!=channel) { return Ok(state); }
        let fingerprint=self.catalog.fingerprint(id);
        let failure=self.catalog.auth_failures.lock().unwrap().get(id).cloned().or_else(||self.store().and_then(|s|s.read_with(|c|{let mut q=c.prepare("SELECT value_json FROM meta WHERE key=?1")?;let mut rows=q.query([format!("provider_auth:{id}")])?;Ok(if let Some(r)=rows.next()?{Some(r.get::<_,String>(0)?)}else{None})}).ok().flatten().and_then(|v|serde_json::from_str(&v).ok())));
        if let Some(failure)=failure.filter(|v|v["fingerprint"].as_str()==Some(fingerprint.as_str())) {state["available"]=json!(false);state["conversation_status"]=json!("auth_invalid");state["reason"]=failure["reason"].clone();state["last_error"]=failure["detail"].clone();}
        let discovered:Vec<String>=serde_json::from_value(state["models"].clone()).unwrap_or_default();
        if recheck && p.kind == "agy" && state["models_error"].is_null() && !discovered.is_empty() && discovered != p.models {
            self.persist_provider_models(id, &discovered)?;
            p.models = discovered.clone();
        }
        let mut entry=self.get_provider(id).unwrap_or(ProviderEntry{id:p.id.clone(),kind:p.kind.clone(),base_url:p.base_url.clone(),models:p.models.clone(),has_key:false,provider:None});
        // Keep the registry metadata and the assembled adapter on the same protocol.
        // In particular provider.save may change the kind of an existing API provider.
        entry.kind = p.kind.clone();
        entry.base_url = p.base_url.clone();
        entry.models=self.runtime_model_ids(&entry.id,&entry.kind,&p.models,&discovered);
        entry.has_key=state["key_set"]==true;
        entry.provider = if !p.kind.starts_with("claude") && p.kind != "agy" { assemble(&p) } else { None };
        self.register(entry);
        self.catalog.states.lock().unwrap().insert(id.into(),state.clone());Ok(state)
    }
    pub async fn recheck_provider(&self,id:&str)->Result<Value>{
        self.catalog.auth_failures.lock().unwrap().remove(id);
        if let Some(store)=self.store(){let key=format!("provider_auth:{id}");store.write_with(move|tx,_|{tx.execute("DELETE FROM meta WHERE key=?1",[key])?;Ok(())})?;}
        self.check_provider_inner(id, true).await
    }
    pub async fn check_all(self:&Arc<Self>){
        let ids:Vec<_>=self.catalog.specs.lock().unwrap().keys().cloned().collect();
        let jobs=ids.into_iter().map(|id|{let registry=Arc::clone(self);tokio::spawn(async move{registry.check_provider(&id).await})}).collect::<Vec<_>>();
        for job in jobs {let _=job.await;}
    }
    pub async fn provider_save(&self,device:&Device,params:Value)->Result<Value>{
        device.require(harness_types::DeviceScope::Manage)?;
        let p:ProviderConfig=serde_json::from_value(params["provider"].clone())?;
        if p.id=="chatgpt" || p.id.is_empty() || p.id.len()>80 || !p.id.chars().all(|c|c.is_ascii_alphanumeric()||c=='-'||c=='_') || !matches!(p.kind.as_str(),"responses"|"chat_completions"|"deepseek"|"anthropic") || p.api_key_env.is_empty() || !p.api_key_env.chars().all(|c|c.is_ascii_alphanumeric()||c=='_') || !(p.base_url.starts_with("http://")||p.base_url.starts_with("https://")) || p.base_url.contains('@') || p.base_url.contains('?') || p.base_url.contains('#') {return Err(Error::invalid());}
        {
            let _save=self.catalog.save_lock.lock().unwrap();
            let path=self.catalog.path.lock().unwrap().clone().ok_or_else(Error::internal)?;
            let mut value:Value=if path.is_file(){serde_json::from_str(&std::fs::read_to_string(&path).map_err(|_|Error::internal())?)?}else{json!({"schema_version":17})};
            let mut providers=self.catalog.specs.lock().unwrap().clone();
            if providers.get(&p.id).is_some_and(|v|v.kind=="chatgpt"||v.kind=="agy"||v.kind.starts_with("claude")){return Err(Error::invalid());}
            providers.insert(p.id.clone(),p.clone());
            value["providers"]=json!(providers.values().filter(|p|p.id!="chatgpt").collect::<Vec<_>>());
            if let Some(parent)=path.parent(){std::fs::create_dir_all(parent).map_err(|_|Error::internal())?;}
            std::fs::write(&path,serde_json::to_string_pretty(&value)?).map_err(|_|Error::internal())?;
            *self.catalog.specs.lock().unwrap()=providers;
        }
        if let Some(store)=self.store() {let key=format!("provider_deleted:{}",p.id);store.write_with(move|tx,_|{tx.execute("DELETE FROM meta WHERE key=?1",[key])?;Ok(())})?;}
        // 添加后立即检测与拉取，不等待首条消息失败 / Check and discover immediately, before the first message.
        self.check_provider(&p.id).await
    }
}

impl Catalog {
    pub(crate) fn state_of(&self, id: &str) -> Option<Value> {
        self.states.lock().ok()?.get(id).cloned()
    }
    #[cfg(test)]
    pub(crate) fn set_test_state(&self,id:&str,state:Value){self.states.lock().unwrap().insert(id.into(),state);}
    pub(crate) fn set_chatgpt_state(&self,state:Value){self.states.lock().unwrap().insert("chatgpt".into(),state); }
    pub(crate) fn fingerprint(&self,id:&str)->String {
        let env=self.specs.lock().unwrap().get(id).map(|p|p.api_key_env.clone()).unwrap_or_default();
        harness_providers::catalog::user_key(&env).map(|key|blake3::hash(key.as_bytes()).to_hex().to_string()).unwrap_or_default()
    }
    // 仅实际回合更新对话权限，不额外消耗对话额度 / Only real turns update chat authorization; no probe conversations.
    pub(crate) fn observe(&self,id:&str,fingerprint:&str,result:&std::result::Result<harness_types::ModelEvent,harness_types::ProviderError>,store:Option<&harness_store::Store>,dispatcher:&crate::replay::Dispatcher,session:&str){
        if let Err(harness_types::ProviderError::AuthRequired{message})=result {
            if self.fingerprint(id)!=fingerprint{return;}
            let p=self.specs.lock().unwrap().get(id).cloned();let Some(p)=p else{return;};
            let key=harness_providers::catalog::user_key(&p.api_key_env).unwrap_or_default();
            let detail:String=if key.is_empty(){message.clone()}else{message.replace(&key,"[REDACTED]")}.chars().take(600).collect();
            let reason=if p.kind=="chatgpt" {
                "ChatGPT 订阅登录已失效，请重新登录；也可手动选择 CPA 或 API key 供应商 / ChatGPT sign-in expired; sign in again or explicitly select CPA / API key".into()
            }else if p.base_url.contains("commandcode.ai"){
                format!("不可用：{} 密钥已过期，请到 commandcode 控制台重新生成密钥，更新导入源并运行 node scripts/import-w16d-keys.mjs --only command 后点重新检测 / Invalid or expired key: regenerate in commandcode, update import source, run the importer, then recheck",p.id)
            }else{format!("不可用：{} 密钥无效或过期，请到供应商控制台重新生成密钥，更新用户级环境变量后点重新检测 / Invalid or expired key: regenerate it, update the user environment variable and recheck",p.id)};
            let failure=json!({"fingerprint":fingerprint,"reason":reason,"detail":detail});self.auth_failures.lock().unwrap().insert(id.into(),failure.clone());
            if let Some(state)=self.states.lock().unwrap().get_mut(id){state["available"]=json!(false);state["conversation_status"]=json!("auth_invalid");state["reason"]=json!(reason);state["last_error"]=json!(detail);}
            if let Some(store)=store {let k=format!("provider_auth:{id}");let v=failure.to_string();let _=store.write_with(move|tx,_|{tx.execute("INSERT INTO meta(key,value_json) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",(k,v))?;Ok(())});}
            crate::runtime_bridge::append_observed_event(dispatcher,session,"provider.warning",None,json!({"code":"PROVIDER_AUTH_INVALID","provider_id":id,"message":reason}),None,crate::auth::now_ms());
        }else if matches!(result,Ok(harness_types::ModelEvent::Finished{..})){
            if let Some(state)=self.states.lock().unwrap().get_mut(id){if state["conversation_status"]!="auth_invalid"{state["conversation_status"]=json!("ready");state["reason"]=json!("可连通，真实对话已验证 / Reachable; actual conversation verified");}}
        }
    }
}

pub(crate) struct HealthStream {
    pub inner:harness_providers::ModelStream,
    pub catalog:Arc<Catalog>,
    pub provider_id:String,
    pub fingerprint:String,
    pub store:Option<harness_store::Store>,
    pub dispatcher:crate::replay::Dispatcher,
    pub session_id:String,
}
impl futures_util::Stream for HealthStream {
    type Item=std::result::Result<harness_types::ModelEvent,harness_types::ProviderError>;
    fn poll_next(mut self:std::pin::Pin<&mut Self>,cx:&mut std::task::Context<'_>)->std::task::Poll<Option<Self::Item>>{
        let result=self.inner.as_mut().poll_next(cx);
        if let std::task::Poll::Ready(Some(item))=&result{self.catalog.observe(&self.provider_id,&self.fingerprint,item,self.store.as_ref(),&self.dispatcher,&self.session_id);}
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_providers::catalog::{merge_agy_models, parse_agy_models_output};

    #[test]
    fn agy_merge_and_persist_updates_config_json_and_preserves_existing_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        let agy = ProviderConfig {
            id: "agy".into(),
            kind: "agy".into(),
            base_url: "agy://cli".into(),
            api_key_env: String::new(),
            models: vec![
                "gemini-4-hydrogen-low".into(),
                "gemini-4-argon-low".into(),
            ],
        };
        std::fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&json!({ "providers": [agy] })).unwrap(),
        )
        .unwrap();

        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let dispatcher = crate::replay::Dispatcher::new(store).unwrap();
        let registry = ProviderRegistry::new(dispatcher);
        registry.configure_catalog(cfg_path.clone(), vec![agy.clone()]);

        // 1. 假 agy models 输出：仅保留 gemini-4-* 并合并持久化 / Fake agy models output merges & persists gemini-4-* only.
        let fake_output = "gemini-4-neon-high	Gemini 4 Neon (High)
gemini-4-carbon-medium	Gemini 4 Carbon (Medium)
gemini-4-argon-medium	Gemini 4 Argon (Medium)
gemini-3.8-flash-high	Gemini 3.8 Flash (High)
claude-opus-5-5-low	Claude Opus 5.5 (Low)
";
        let discovered = parse_agy_models_output(fake_output);
        let merged = merge_agy_models(&agy.models, &discovered);
        registry.persist_provider_models("agy", &merged).unwrap();

        let saved: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
        let saved_models: Vec<String> = serde_json::from_value(saved["providers"][0]["models"].clone()).unwrap();
        assert!(saved_models.iter().all(|id| !id.starts_with("gemini-4-argon-")));
        assert_eq!(
            saved_models,
            vec![
                "gemini-4-hydrogen-low",
                "gemini-4-neon-high",
                "gemini-4-carbon-medium",
            ]
        );

        // 2. 失败（解析为空）时不调用 persist_provider_models，现有列表不清空 / Failure does not clear existing list.
        let empty = parse_agy_models_output("claude-opus-5-5-low	Claude
");
        assert!(empty.is_empty());
        let after_fail: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
        let after_models: Vec<String> = serde_json::from_value(after_fail["providers"][0]["models"].clone()).unwrap();
        assert_eq!(after_models, saved_models);
    }
}
