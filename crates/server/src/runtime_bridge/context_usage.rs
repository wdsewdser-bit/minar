use super::*;
impl ProviderRegistry {
    pub(crate) fn model_window(&self,provider:&str,model:&str)->Option<u64> {
        let entry=self.list_entries().into_iter().find(|p|p.id==provider);
        if entry.as_ref().is_some_and(|p|p.kind=="agy") {return self.agy_bridge().map(|b|b.context_window(model));}
        let table=harness_providers::capabilities::CapabilityTable::default();
        table.get(provider,model).or_else(||table.get_by_model_id(model)).map(|m|m.context_window)
    }
    pub(crate) fn context_usage_value(&self,provider:&str,model:&str,tokens:u64,source:&str)->Value {
        let window=self.model_window(provider,model);
        json!({"context_tokens":tokens,"context_window":window,"used_percent":window.filter(|w|*w>0).map(|w|tokens as f64/w as f64*100.0),"source":source,"provider_id":provider,"model_id":model,"observed_at_ms":auth::now_ms()})
    }
}
