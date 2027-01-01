import { t } from '../protocol/i18n/translate.ts'
import { interruptTurn } from '../protocol/rpc/turn.ts'
import type { AuthSessionInfo, DeviceScope } from '../protocol/types.ts'

export const DEFAULT_SERVER_ORIGIN = 'http://127.0.0.1:8787'

export type AuthState =
  | {
      readonly mode: 'web'
      readonly csrfToken: string
      readonly deviceId: string
      readonly scopes: DeviceScope[]
    }
  | { readonly mode: 'unauthenticated' }

export function normalizeOrigin(raw: string): string {
  const trimmed = raw.trim()
  if (!trimmed) return ''
  return trimmed.replace(/\/+$/, '')
}

function safeWindowUrl(): string | null {
  if (typeof window === 'undefined') return null
  try {
    const href = window.location?.href
    return typeof href === 'string' && href.trim() ? href.trim() : null
  } catch {
    return null
  }
}

function parseHttpUrl(raw: string): URL | null {
  try {
    const parsed = new URL(raw)
    if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
      return parsed
    }
    return null
  } catch {
    return null
  }
}

export function isLoopbackHostname(hostname: string): boolean {
  const lower = hostname.toLowerCase()
  return lower === '127.0.0.1' || lower === 'localhost' || lower === '::1' || lower === '[::1]'
}

export function isLoopbackOrigin(origin: string): boolean {
  const normalized = normalizeOrigin(origin)
  if (normalized) {
    const parsed = parseHttpUrl(normalized)
    return parsed ? isLoopbackHostname(parsed.hostname) : false
  }
  const pageUrl = safeWindowUrl()
  const parsed = pageUrl ? parseHttpUrl(pageUrl) : parseHttpUrl(DEFAULT_SERVER_ORIGIN)
  return parsed ? isLoopbackHostname(parsed.hostname) : true
}

/**
 * Resolves the initial HTTP origin used for auth and out-of-band API requests.
 * Same-origin relative URLs (`""`) by default unless an explicit override is passed.
 */
export function resolveInitialServerOrigin(override?: string): string {
  if (override?.trim()) {
    return normalizeOrigin(override)
  }
  return ''
}

/**
 * Computes the WebSocket RPC URL (`ws://.../rpc` or `wss://.../rpc`).
 * Uses `window.location` for same-origin web hosting and falls back to loopback in headless tests.
 */
export function resolveRpcWsUrl(origin: string): string {
  const normalized = normalizeOrigin(origin)
  let base: URL | null = null
  if (normalized) {
    base = parseHttpUrl(normalized)
  } else {
    const pageUrl = safeWindowUrl()
    base = (pageUrl ? parseHttpUrl(pageUrl) : null) ?? parseHttpUrl(DEFAULT_SERVER_ORIGIN)
  }
  const target = base ?? new URL(DEFAULT_SERVER_ORIGIN)
  const wsProto = target.protocol === 'https:' ? 'wss:' : 'ws:'
  return `${wsProto}//${target.host}/rpc`
}

async function fetchWebSession(
  origin: string,
  fetchImpl: typeof fetch,
): Promise<AuthSessionInfo | null> {
  const res = await fetchImpl(`${origin}/auth/session`, {
    method: 'GET',
    credentials: 'same-origin',
    cache: 'no-store',
  })
  if (res.status === 401 || res.status === 403) {
    return null
  }
  if (!res.ok) {
    throw new Error(`/auth/session failed: ${res.status}`)
  }
  return (await res.json()) as AuthSessionInfo
}

/**
 * Ensures the browser has an authenticated session cookie:
 * 1. Checks `GET /auth/session`.
 * 2. On 401/403 against loopback, auto-authenticates via `POST /auth/local/browser`
 *    and retries `GET /auth/session`.
 */
export async function ensureAuthenticated(
  origin: string,
  fetchImpl: typeof fetch = fetch,
): Promise<AuthState> {
  const base = normalizeOrigin(origin)
  const existing = await fetchWebSession(base, fetchImpl)
  if (existing) {
    return {
      mode: 'web',
      csrfToken: existing.csrf_token,
      deviceId: existing.device_id,
      scopes: existing.scopes,
    }
  }

  if (isLoopbackOrigin(base)) {
    const localRes = await fetchImpl(`${base}/auth/local/browser`, {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: '{}',
    })
    if (localRes.ok) {
      const retried = await fetchWebSession(base, fetchImpl)
      if (retried) {
        return {
          mode: 'web',
          csrfToken: retried.csrf_token,
          deviceId: retried.device_id,
          scopes: retried.scopes,
        }
      }
    }
  }

  return { mode: 'unauthenticated' }
}

/**
 * Pairs this browser with a one-time pairing code (or loopback master key) via
 * `POST ${origin}/auth/pair/consume`, storing the HttpOnly browser session cookie.
 */
export async function pairWithCode(
  origin: string,
  codeOrToken: string,
  label = 'web',
  fetchImpl: typeof fetch = fetch,
): Promise<AuthState> {
  const base = normalizeOrigin(origin)
  const res = await fetchImpl(`${base}/auth/pair/consume`, {
    method: 'POST',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      code_or_token: codeOrToken,
      label: label.trim() || 'web',
      client_kind: 'web',
    }),
  })
  if (!res.ok) {
    const body = (await res.json().catch(() => null)) as { error?: { message?: string } } | null
    if (body?.error?.message === 'MASTER_KEY_LOOPBACK_ONLY') {
      throw new Error(
        t(
          'The master key works only on the computer itself. On the phone, scan the QR code that the computer shows',
        ),
      )
    }
    throw new Error(
      res.status === 401
        ? t(
            'This pairing code is wrong, was used already or has expired. Create a new one on a computer that is signed in',
          )
        : t('Pairing failed (HTTP {status}). Check the network and the address of the server', {
            status: res.status,
          }),
    )
  }

  const session = await fetchWebSession(base, fetchImpl)
  if (!session) {
    throw new Error('/auth/session did not return an authenticated browser session after pairing')
  }
  return {
    mode: 'web',
    csrfToken: session.csrf_token,
    deviceId: session.device_id,
    scopes: session.scopes,
  }
}

/**
 * Out-of-band browser turn stop via `POST ${origin}/api/turn/interrupt` with
 * `credentials: "same-origin"` and `X-Harness-CSRF`.
 */
export function interruptTurnWeb(
  authState: AuthState,
  origin: string,
  sessionId: string,
  runId: string,
  fetchImpl: typeof fetch = fetch,
): Promise<{ status: 'requested' | 'already_terminal' }> {
  if (authState.mode === 'unauthenticated') {
    return Promise.reject(new Error('Cannot interrupt turn while unauthenticated'))
  }
  const base = normalizeOrigin(origin)
  const webSend: typeof fetch = (input, init) => {
    const target = typeof input === 'string' && input.startsWith('/') ? `${base}${input}` : input
    return fetchImpl(target, {
      ...init,
      credentials: 'same-origin',
      headers: {
        'Content-Type': 'application/json',
        'X-Harness-CSRF': authState.csrfToken,
      },
    })
  }
  return interruptTurn(sessionId, runId, authState.csrfToken, webSend)
}

/** Browser logout via `POST ${origin}/auth/logout` with `X-Harness-CSRF`. */
export async function logoutWeb(
  authState: AuthState,
  origin: string,
  fetchImpl: typeof fetch = fetch,
): Promise<void> {
  if (authState.mode === 'unauthenticated') return
  const base = normalizeOrigin(origin)
  const res = await fetchImpl(`${base}/auth/logout`, {
    method: 'POST',
    credentials: 'same-origin',
    headers: {
      'Content-Type': 'application/json',
      'X-Harness-CSRF': authState.csrfToken,
    },
    body: '{}',
  })
  if (!res.ok) {
    throw new Error(`/auth/logout failed: ${res.status}`)
  }
}
