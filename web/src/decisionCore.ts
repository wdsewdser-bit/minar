export interface DecisionSettings {
  api_key_env: string;
  prefetch_backend: "low" | "gemini";
  prefetch_locate: "local" | "low";
  prefetch_threshold: number;
  relevance_threshold: number;
  max_files: number;
  timeout_ms: number;
  keys?: Array<{ index: number; suffix: string; status: string; exhausted_until_ms: number; cooldown_until_ms: number }>;
  configured: boolean;
  reason: string | null;
}
export function decisionNotice(settings: DecisionSettings): string | null {
  if (settings.prefetch_backend !== "gemini") return null;
  return settings.reason ?? (settings.configured ? null : "未配置 key / 决策 API 未配置");
}
export function decisionPatch(s: DecisionSettings) {
  return { api_key_env: s.api_key_env, prefetch_backend: s.prefetch_backend,
    prefetch_threshold: s.prefetch_threshold, relevance_threshold: s.relevance_threshold,
    max_files: s.max_files, timeout_ms: s.timeout_ms, prefetch_locate: s.prefetch_locate };
}
