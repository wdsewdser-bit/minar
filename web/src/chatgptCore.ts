import { formatTime } from "./lib/format/time.ts";
export function chatGptAuthorizationUrl(value: unknown): string {
  if (typeof value !== "string") throw new Error("授权地址无效");
  const parsed = new URL(value);
  if (parsed.origin !== "https://auth.openai.com" || parsed.username || parsed.password)
    throw new Error("授权地址无效");
  return parsed.href;
}

export interface ChatGptAccount {
  key: string;
  email: string | null;
  display_name: string | null;
  active: boolean;
  needs_login?: boolean;
  space_type: "personal" | "team" | "unknown";
  plan_type: string | null;
  workspace_name: string | null;
  cooldown_until: number | null;
  cooldown_estimated: boolean;
  using_credits?: boolean;
  quota: { windows: { limit_id: string; window_minutes: number; used_percent: number; reset_at_ms: number | null }[] };
}

export function chatGptWindowLabel(account: ChatGptAccount, minutes: 300 | 10080): string {
  const label = minutes === 300 ? "5 小时" : "周额度";
  const window = account.quota.windows.find((w) => w.limit_id === "codex" && w.window_minutes === minutes);
  if (!window) return `${label}：暂无数据`;
  const reset = window.reset_at_ms ? `（${formatTime(window.reset_at_ms)} 重置）` : "";
  return `${label}：剩余 ${Math.round(100 - window.used_percent)}%${reset}`;
}
