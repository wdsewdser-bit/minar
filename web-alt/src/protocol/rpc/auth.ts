import { t } from "../i18n/translate.ts";
import type { AuthSessionInfo } from "../types.ts";

export type AuthProbeResult = "valid" | "invalid" | "unknown";

/**
 * Ask /auth/session once: 401/403 means the device was revoked or expired, anything else is a network
 * problem.
 */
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
        t("The master key works only on the computer itself. On the phone, scan the QR code that the computer shows"),
      );
    }
    throw new Error(
      local
        ? t("This sign-in link has expired or was used already. Restart the service, or sign in with the master key")
        : res.status === 401
          ? t(
              "This pairing code is wrong, was used already or has expired. Create a new one on a computer that is signed in",
            )
          : t("Pairing failed (HTTP {status}). Check the network and the address of the server", {
              status: res.status,
            }),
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
