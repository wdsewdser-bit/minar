export interface CacheKeepaliveConfig {
  enabled: boolean;
  max_idle_keepalives: number;
  subagent_max_idle_keepalives: number;
  min_prefix_tokens: number;
  max_consecutive_failures: number;
  max_rate_limit_percent: number;
  providers: Record<string, number>;
  models: Record<string, Record<string, number>>;
  provider_max_idle_keepalives: Record<string, number>;
  model_max_idle_keepalives: Record<string, Record<string, number>>;
}
export interface CacheKeepaliveStatus { cache_metrics_note?:string; state?: string; reason?: string | null; ttl_secs?: number; ttl_source?: string; count?: number; max_idle_keepalives?: number; next_at_ms?: number | null; background_active?: boolean }
const reasons: Record<string,string> = {disabled:'已关闭',awaiting_baseline:'等待真实请求建立基线',turn_running:'回合运行中',prefix_too_small:'缓存前缀不足',idle_limit:'已达次数上限',failure_limit:'连续失败或未命中',quota_limit:'额度达到停止阈值',ttl_expired:'缓存已过期',backend_changed:'备用供应商已变化，等待真实请求命中',configuration_changed:'配置变化，等待真实请求命中',ttl_configuration_changed:'TTL 变化，等待真实请求',context_changed:'上下文已变更',model_or_effort_changed:'模型或思考强度已变更'};
export function cacheKeepaliveText(s: CacheKeepaliveStatus | null | undefined): string {
  if (!s) return '保活：等待状态';
  const count='已保活 '+(s.count??0)+'/'+(s.max_idle_keepalives??1)+' 次';
  const metrics=s.cache_metrics_note ? ' · '+s.cache_metrics_note : '';
  const ttl=s.ttl_secs ? ' · TTL '+s.ttl_secs+'s（'+({model:'模型覆盖',provider:'供应商设置',default:'默认值'}[s.ttl_source??'default']??s.ttl_source)+'）'+metrics : metrics;
  if (s.reason) return count+' · 已停止：'+(reasons[s.reason]??s.reason)+ttl;
  return count+(s.background_active?'（后台任务期间不限次数）':'')+' · 保活中，下次 '+(s.next_at_ms?new Date(s.next_at_ms).toLocaleTimeString('zh-CN',{hour:'2-digit',minute:'2-digit',second:'2-digit'}):'等待排程')+ttl;
}
