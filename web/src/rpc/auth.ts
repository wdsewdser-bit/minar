import type { AuthSessionInfo } from "../types.ts";

export type AuthProbeResult = "valid" | "invalid" | "unknown";

/** 请求一次 /auth/session：401/403 说明设备已被撤销或过期，其它失败按网络问题处理。
 *  Ask /auth/session once: 401/403 means the device was revoked or expired, anything else is a network problem. */
export async function probeAuthSession(baseUrl = ""): Promise<AuthProbeResult> {
  if (typeof fetch !== "function") return "unknown";
  try {
    const res = await fetch(`${baseUrl}/auth/session`, {
      method: "GET",
      credentials: "same-origin",
      cache: "no-store",
    });
    if (res.status === 401 || res.status === 403) return "invalid";
    if (res.ok) return "valid";
    return "unknown";
  } catch {
    return "unknown";
  }
}

export async function fetchAuthSession(baseUrl = ""): Promise<AuthSessionInfo | null> {
  const res = await fetch(`${baseUrl}/auth/session`, {
    method: "GET",
    credentials: "same-origin",
  });
  if (res.status === 401 || res.status === 403) {
    return null;
  }
  if (!res.ok) {
    throw new Error(`/auth/session failed: ${res.status}`);
  }
  return (await res.json()) as AuthSessionInfo;
}

export async function pairConsume(
  codeOrToken: string,
  label = "web",
  baseUrl = "",
  local = false,
): Promise<{ device_id: string; scopes: string[]; expires_at_ms?: number | null }> {
  const res = await fetch(`${baseUrl}/auth/${local ? "local" : "pair"}/consume`, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(
      local
        ? { token: codeOrToken }
        : {
            code_or_token: codeOrToken,
            label,
            client_kind: "web",
          },
    ),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => null);
    if (body?.error?.message === "MASTER_KEY_LOOPBACK_ONLY") {
      throw new Error(
        "主密钥只能在电脑本机使用，手机请扫电脑上的配对二维码 / Master key is local-only; scan the PC pairing QR on your phone",
      );
    }
    throw new Error(
      local
        ? "本机登录链接已过期或已使用，请重启服务或用主密钥登录 / Local link expired or used; restart or use the master key"
        : res.status === 401
          ? "配对码无效、已使用或已过期，请在已登录电脑重新生成配对码后重试 / Pair code invalid, used or expired; generate a fresh code on the paired desktop"
          : `配对失败，请检查网络或服务地址后重试 / Pair failed; check connectivity and server address (${res.status})`,
    );
  }
  return await res.json();
}

export async function logoutSession(csrfToken: string, baseUrl = ""): Promise<void> {
  const res = await fetch(`${baseUrl}/auth/logout`, {
    method: "POST",
    credentials: "same-origin",
    headers: {
      "Content-Type": "application/json",
      "X-Harness-CSRF": csrfToken,
    },
    body: "{}",
  });
  if (!res.ok) {
    throw new Error(`/auth/logout failed: ${res.status}`);
  }
}
