use super::*;
impl ProviderRegistry {
    pub(crate) fn model_window(&self, provider: &str, model: &str) -> Option<u64> {
        let entry = self.list_entries().into_iter().find(|p| p.id == provider);
        let kind = entry.as_ref().map(|p| p.kind.as_str()).unwrap_or("");
        let table = self.capability_table();
        if let Some(w) = table.context_window_for(provider, kind, model) {
            return Some(w);
        }
        if kind == "agy" {
            return self.agy_bridge().map(|b| b.context_window(model));
        }
        None
    }
    pub(crate) fn context_usage_value(&self, provider: &str, model: &str, tokens: u64, source: &str) -> Value {
        let window = self.model_window(provider, model);
        json!({"context_tokens":tokens,"context_window":window,"used_percent":window.filter(|w|*w>0).map(|w|tokens as f64/w as f64*100.0),"source":source,"provider_id":provider,"model_id":model,"observed_at_ms":auth::now_ms()})
    }
}
