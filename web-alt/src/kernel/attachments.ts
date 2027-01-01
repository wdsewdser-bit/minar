import { t } from '../protocol/i18n/translate.ts'
import {
  type DrainRetryOptions,
  HotDrainingError,
  isDrainingStatus,
  retryWhileDraining,
} from '../protocol/rpc/hotRetry.ts'
import type { UploadedAttachment } from '../protocol/types.ts'
import { type AuthState, normalizeOrigin } from './auth.ts'

export const MAX_IMAGE_ATTACHMENT_BYTES = 5 * 1024 * 1024
export const MAX_FILE_ATTACHMENT_BYTES = 20 * 1024 * 1024

export const SUPPORTED_IMAGE_MIME_TYPES: readonly string[] = [
  'image/png',
  'image/jpeg',
  'image/gif',
  'image/webp',
]

export interface AttachmentValidationInput {
  readonly name: string
  readonly type: string
  readonly size: number
}

export interface AttachmentUploadInput {
  readonly name: string
  readonly type: string
  readonly data: Uint8Array
}

export interface UploadAttachmentOptions {
  readonly fetchImpl?: typeof fetch
  readonly signal?: AbortSignal
  readonly onWaiting?: (waiting: boolean) => void
  readonly retry?: DrainRetryOptions
}

export function isImageAttachmentType(mimeType: string): boolean {
  return mimeType.toLowerCase().startsWith('image/')
}

export function validateAttachmentFile(file: AttachmentValidationInput): string | undefined {
  if (file.size === 0) return t('An empty file cannot be uploaded')
  const normalizedType = file.type.trim().toLowerCase()
  const isImage = isImageAttachmentType(normalizedType)
  if (isImage && !SUPPORTED_IMAGE_MIME_TYPES.includes(normalizedType)) {
    return t('Pictures must be PNG, JPEG, GIF or WebP')
  }
  if (file.size > (isImage ? MAX_IMAGE_ATTACHMENT_BYTES : MAX_FILE_ATTACHMENT_BYTES)) {
    return isImage ? t('A picture can have at most 5 MiB') : t('A file can have at most 20 MiB')
  }
  return undefined
}

export const PICTURES_LEFT_OUT = t(
  'Picture not delivered: without its gateway AGY leaves pictures out. Text and files can still be sent',
)

export function visionNotice(
  kind: string,
  _model: string,
  supports?: boolean,
  agyGateway?: boolean,
): string | undefined {
  if (kind === 'agy' && !agyGateway) return PICTURES_LEFT_OUT
  if (supports === false)
    return t('This model cannot see pictures. Choose one that can, then send again')
  return undefined
}

export function buildAttachmentUrl(
  attachment: Pick<UploadedAttachment, 'session_id' | 'id'>,
  origin = '',
): string {
  const base = normalizeOrigin(origin)
  return `${base}/api/sessions/${encodeURIComponent(attachment.session_id)}/attachments/${encodeURIComponent(attachment.id)}`
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function parseErrorCode(body: string): string {
  try {
    const parsed: unknown = JSON.parse(body)
    if (isRecord(parsed) && isRecord(parsed.error) && typeof parsed.error.message === 'string') {
      return parsed.error.message
    }
  } catch {
    // Non-JSON response body.
  }
  return ''
}

export function formatAttachmentUploadError(status: number, body: string): string {
  const code = parseErrorCode(body)
  if (code === 'STORAGE_FULL') {
    return t(
      'The disk of the server is nearly full: at least 1 GB must stay free on the data drive. Free some space, then try again',
    )
  }
  if (code === 'ATTACHMENT_QUOTA_EXCEEDED') {
    return t(
      'This session has reached its limit for attachments (200 files or 200 MiB). Start a new session to send more',
    )
  }
  if (code === 'IMAGE_TOO_LARGE') {
    return t('The picture has more than 5 MiB. Make it smaller, then try again')
  }
  if (code === 'UNSUPPORTED_IMAGE_FORMAT') {
    return t(
      'This picture cannot be used: its format is not supported, or its content does not match its type (PNG, JPEG, GIF and WebP work)',
    )
  }
  return t(
    'Not uploaded ({status}). Check the login, the type of the file and the limits, then try again',
    {
      status,
    },
  )
}

function parseUploadedAttachment(raw: unknown): UploadedAttachment | null {
  if (!isRecord(raw)) return null
  const { id, session_id, name, blob, url } = raw
  if (
    typeof id !== 'string' ||
    typeof session_id !== 'string' ||
    typeof name !== 'string' ||
    !isRecord(blob)
  ) {
    return null
  }
  if (
    typeof blob.blake3 !== 'string' ||
    typeof blob.bytes !== 'number' ||
    typeof blob.media_type !== 'string'
  ) {
    return null
  }
  return {
    id,
    session_id,
    name,
    blob: {
      blake3: blob.blake3,
      bytes: blob.bytes,
      media_type: blob.media_type,
    },
    ...(typeof url === 'string' ? { url } : {}),
  }
}

function toArrayBuffer(bytes: Uint8Array): ArrayBuffer {
  const copy = new Uint8Array(bytes.byteLength)
  copy.set(bytes)
  return copy.buffer
}

export async function uploadAttachmentWeb(
  authState: AuthState,
  origin: string,
  sessionId: string,
  file: AttachmentUploadInput,
  options: UploadAttachmentOptions = {},
): Promise<UploadedAttachment> {
  if (authState.mode === 'unauthenticated') {
    throw new Error('Cannot upload attachment while unauthenticated')
  }
  const validationErr = validateAttachmentFile({
    name: file.name,
    type: file.type,
    size: file.data.byteLength,
  })
  if (validationErr) {
    throw new Error(validationErr)
  }

  const base = normalizeOrigin(origin)
  const url = `${base}/api/sessions/${encodeURIComponent(sessionId)}/attachments/upload/${encodeURIComponent(file.name)}`
  const contentType = file.type.trim() || 'application/octet-stream'
  const fetchImpl = options.fetchImpl ?? fetch
  const bodyBuffer = toArrayBuffer(file.data)

  const attempt = async (): Promise<UploadedAttachment> => {
    const res = await fetchImpl(url, {
      method: 'POST',
      credentials: 'same-origin',
      headers: {
        'Content-Type': contentType,
        'X-Harness-CSRF': authState.csrfToken,
      },
      body: bodyBuffer,
      ...(options.signal ? { signal: options.signal } : {}),
    })
    const responseText = await res.text()
    if (res.ok) {
      let parsed: unknown
      try {
        parsed = JSON.parse(responseText)
      } catch {
        throw new Error(t('The answer to the upload is not valid'))
      }
      const attachment = parseUploadedAttachment(parsed)
      if (!attachment) {
        throw new Error(t('The answer to the upload is not valid'))
      }
      return attachment
    }
    if (isDrainingStatus(res.status, responseText)) {
      throw new HotDrainingError()
    }
    throw new Error(formatAttachmentUploadError(res.status, responseText))
  }

  return retryWhileDraining(attempt, undefined, {
    ...options.retry,
    onWaiting: options.onWaiting ?? options.retry?.onWaiting,
    cancelled: () => Boolean(options.signal?.aborted || options.retry?.cancelled?.()),
  })
}
