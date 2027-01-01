import { bi } from './i18n.ts'
/**
 * CSP-compliant local wallpaper persistence & image compression.
 *
 * Official Minar `harness` serves strict `img-src 'self' blob: data:`, which blocks
 * external remote image URLs, and `localStorage` has a ~5 MB origin cap. Wallpapers
 * are therefore downscaled client-side, stored as compact Blobs in IndexedDB, and
 * rendered through managed `blob:` ObjectURLs with explicit revocation.
 */

export type WallpaperFit = 'cover' | 'contain'

export interface WallpaperSettings {
  readonly hasImage: boolean
  readonly fileName: string
  readonly byteSize: number
  readonly width: number
  readonly height: number
  /** Opacity of the theme-matched `--ui-paper` readability veil (0.35–0.95). */
  readonly scrimOpacity: number
  /** Backdrop blur radius in pixels (0–16). */
  readonly blurPx: number
  readonly fit: WallpaperFit
  /** Horizontal focal point percentage (0–100, default 50). */
  readonly posX: number
  /** Vertical focal point percentage (0–100, default 50). */
  readonly posY: number
  readonly applyToSidebar: boolean
}

export const DEFAULT_WALLPAPER_SETTINGS: WallpaperSettings = {
  hasImage: false,
  fileName: '',
  byteSize: 0,
  width: 0,
  height: 0,
  scrimOpacity: 0.82,
  blurPx: 0,
  fit: 'cover',
  posX: 50,
  posY: 50,
  applyToSidebar: true,
}

const DB_NAME = 'minar-ui-assets'
const DB_VERSION = 1
const STORE_NAME = 'wallpapers'
const ACTIVE_KEY = 'active'
const MAX_DIMENSION = 2560
const MAX_RAW_BYTES = 25 * 1024 * 1024

function clamp(val: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, val))
}

export function sanitizeWallpaperSettings(raw: unknown): WallpaperSettings {
  if (!raw || typeof raw !== 'object') return DEFAULT_WALLPAPER_SETTINGS
  const r = raw as Record<string, unknown>
  const scrimRaw =
    typeof r.scrimOpacity === 'number' && Number.isFinite(r.scrimOpacity)
      ? r.scrimOpacity
      : DEFAULT_WALLPAPER_SETTINGS.scrimOpacity
  const blurRaw =
    typeof r.blurPx === 'number' && Number.isFinite(r.blurPx)
      ? r.blurPx
      : DEFAULT_WALLPAPER_SETTINGS.blurPx
  const posXRaw =
    typeof r.posX === 'number' && Number.isFinite(r.posX) ? r.posX : DEFAULT_WALLPAPER_SETTINGS.posX
  const posYRaw =
    typeof r.posY === 'number' && Number.isFinite(r.posY) ? r.posY : DEFAULT_WALLPAPER_SETTINGS.posY
  const fit: WallpaperFit = r.fit === 'contain' ? 'contain' : 'cover'

  return {
    hasImage: Boolean(r.hasImage),
    fileName: typeof r.fileName === 'string' ? r.fileName.slice(0, 120) : '',
    byteSize:
      typeof r.byteSize === 'number' && Number.isFinite(r.byteSize) && r.byteSize >= 0
        ? Math.round(r.byteSize)
        : 0,
    width:
      typeof r.width === 'number' && Number.isFinite(r.width) && r.width >= 0
        ? Math.round(r.width)
        : 0,
    height:
      typeof r.height === 'number' && Number.isFinite(r.height) && r.height >= 0
        ? Math.round(r.height)
        : 0,
    scrimOpacity: Math.round(clamp(scrimRaw, 0.35, 0.95) * 100) / 100,
    blurPx: Math.round(clamp(blurRaw, 0, 16)),
    fit,
    posX: Math.round(clamp(posXRaw, 0, 100)),
    posY: Math.round(clamp(posYRaw, 0, 100)),
    applyToSidebar:
      typeof r.applyToSidebar === 'boolean'
        ? r.applyToSidebar
        : DEFAULT_WALLPAPER_SETTINGS.applyToSidebar,
  }
}

export function isIndexedDbAvailable(): boolean {
  return typeof indexedDB !== 'undefined'
}

function openWallpaperDb(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    if (!isIndexedDbAvailable()) {
      reject(
        new Error(
          bi(
            'IndexedDB local image storage is unavailable in this environment',
            '当前环境不支持 IndexedDB 本地图片存储',
          ),
        ),
      )
      return
    }
    const req = indexedDB.open(DB_NAME, DB_VERSION)
    req.onupgradeneeded = () => {
      const db = req.result
      if (!db.objectStoreNames.contains(STORE_NAME)) {
        db.createObjectStore(STORE_NAME)
      }
    }
    req.onsuccess = () => resolve(req.result)
    req.onerror = () =>
      reject(
        req.error ?? new Error(bi('Could not open local image storage', '打开本地图片存储失败')),
      )
  })
}

export async function saveWallpaperBlob(blob: Blob): Promise<void> {
  const db = await openWallpaperDb()
  try {
    await new Promise<void>((resolve, reject) => {
      const tx = db.transaction(STORE_NAME, 'readwrite')
      tx.objectStore(STORE_NAME).put(blob, ACTIVE_KEY)
      tx.oncomplete = () => resolve()
      tx.onerror = () =>
        reject(tx.error ?? new Error(bi('Could not write wallpaper image', '写入背景图片失败')))
    })
  } finally {
    db.close()
  }
}

export async function loadWallpaperBlob(): Promise<Blob | null> {
  if (!isIndexedDbAvailable()) return null
  let db: IDBDatabase
  try {
    db = await openWallpaperDb()
  } catch {
    return null
  }
  try {
    return await new Promise<Blob | null>((resolve, reject) => {
      const tx = db.transaction(STORE_NAME, 'readonly')
      const req = tx.objectStore(STORE_NAME).get(ACTIVE_KEY)
      req.onsuccess = () => {
        const res = req.result
        resolve(res instanceof Blob ? res : null)
      }
      req.onerror = () =>
        reject(req.error ?? new Error(bi('Could not read wallpaper image', '读取背景图片失败')))
    })
  } catch {
    return null
  } finally {
    db.close()
  }
}

export async function clearWallpaperBlob(): Promise<void> {
  if (!isIndexedDbAvailable()) return
  let db: IDBDatabase
  try {
    db = await openWallpaperDb()
  } catch {
    return
  }
  try {
    await new Promise<void>((resolve, reject) => {
      const tx = db.transaction(STORE_NAME, 'readwrite')
      tx.objectStore(STORE_NAME).delete(ACTIVE_KEY)
      tx.oncomplete = () => resolve()
      tx.onerror = () =>
        reject(tx.error ?? new Error(bi('Could not clear wallpaper image', '清除背景图片失败')))
    })
  } finally {
    db.close()
  }
}

export interface PreparedWallpaper {
  readonly blob: Blob
  readonly width: number
  readonly height: number
  readonly byteSize: number
  readonly fileName: string
}

function loadHtmlImage(file: File): Promise<{
  readonly img: HTMLImageElement
  readonly cleanup: () => void
}> {
  return new Promise((resolve, reject) => {
    const objectUrl = URL.createObjectURL(file)
    const img = new Image()
    img.onload = () => resolve({ img, cleanup: () => URL.revokeObjectURL(objectUrl) })
    img.onerror = () => {
      URL.revokeObjectURL(objectUrl)
      reject(
        new Error(
          bi(
            'Could not decode the image. Choose a valid PNG, JPG or WebP image.',
            '无法解析该图片文件，请选择有效的 PNG / JPG / WebP 图片',
          ),
        ),
      )
    }
    img.src = objectUrl
  })
}

function canvasToBlob(
  canvas: HTMLCanvasElement,
  mime: string,
  quality: number,
): Promise<Blob | null> {
  return new Promise((resolve) => {
    canvas.toBlob((blob) => resolve(blob), mime, quality)
  })
}

/**
 * Validates and downscales a user-picked image file into a compact WebP/JPEG Blob
 * suitable for IndexedDB persistence under strict `img-src 'self' blob: data:` CSP.
 */
export async function prepareWallpaperFile(file: File): Promise<PreparedWallpaper> {
  if (!file.type.startsWith('image/')) {
    throw new Error(
      bi(
        'Only image files are supported (PNG / JPG / WebP / GIF)',
        '仅支持图片文件（PNG / JPG / WebP / GIF）',
      ),
    )
  }
  if (file.size > MAX_RAW_BYTES) {
    throw new Error(
      bi(
        'Image exceeds the 25 MB limit. Choose a smaller image.',
        '图片体积超过 25 MB 上限，请选择更小的图片',
      ),
    )
  }

  const { img, cleanup } = await loadHtmlImage(file)
  try {
    const srcW = Math.max(1, img.naturalWidth)
    const srcH = Math.max(1, img.naturalHeight)
    const scale = Math.min(1, MAX_DIMENSION / Math.max(srcW, srcH))
    const targetW = Math.max(1, Math.round(srcW * scale))
    const targetH = Math.max(1, Math.round(srcH * scale))

    // If image is already compact (< 1.5 MB) and within bounds, keep original lossless/quality blob
    if (scale === 1 && file.size <= 1.5 * 1024 * 1024) {
      return {
        blob: file,
        width: srcW,
        height: srcH,
        byteSize: file.size,
        fileName: file.name || 'wallpaper',
      }
    }

    const canvas = document.createElement('canvas')
    canvas.width = targetW
    canvas.height = targetH
    const ctx = canvas.getContext('2d')
    if (!ctx) {
      return {
        blob: file,
        width: srcW,
        height: srcH,
        byteSize: file.size,
        fileName: file.name || 'wallpaper',
      }
    }
    ctx.drawImage(img, 0, 0, targetW, targetH)
    const compressed =
      (await canvasToBlob(canvas, 'image/webp', 0.86)) ??
      (await canvasToBlob(canvas, 'image/jpeg', 0.88)) ??
      file
    const finalBlob = compressed.size < file.size || scale < 1 ? compressed : file
    return {
      blob: finalBlob,
      width: targetW,
      height: targetH,
      byteSize: finalBlob.size,
      fileName: file.name || 'wallpaper',
    }
  } finally {
    cleanup()
  }
}
