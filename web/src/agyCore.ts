export function agyAuthorizationUrl(value: unknown): string {
  if (typeof value !== "string") throw new Error("授权地址无效");
  const parsed = new URL(value);
  if (parsed.origin !== "https://accounts.google.com" || parsed.username || parsed.password) {
    throw new Error("授权地址无效");
  }
  return parsed.href;
}

export interface AgyAccount {
  key: string;
  slot: string;
  email: string | null;
  active: boolean;
  added_at_ms: number | null;
  last_used_at_ms: number | null;
  needs_login: boolean;
  cooldown_until: number | null;
  cooldown_estimated: boolean;
  last_error: string | null;
}

export interface AgyStatusResponse {
  logged_in: boolean;
  active: string | null;
  auto_rotate: boolean;
  login_state: string;
  authorization_url: string | null;
  browser_opened_by_cli: boolean;
  plan_options?: string[];
  plan_max?: number | null;
  accounts_root?: string;
  accounts: AgyAccount[];
}
