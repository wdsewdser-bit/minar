import { bi } from './i18n.ts'
import { type Appearance, mixSrgb, type PaletteTokens } from './tokens.ts'

/**
 * Pure-TypeScript multi-layer custom theme compiler & WCAG AA contrast auditor.
 *
 * Zero DOM/framework imports so it runs identically in Node unit tests and browser
 * runtime. Users edit up to 6 semantic color layers per appearance (light / dark);
 * all 30+ dependent interaction, border, selection, and contrast tokens are derived
 * deterministically from those seeds.
 */

export const CUSTOM_THEME_LAYER_KEYS = [
  'paper',
  'frame',
  'raised',
  'userBubble',
  'accent',
  'ink',
] as const

export type CustomThemeLayerKey = (typeof CUSTOM_THEME_LAYER_KEYS)[number]

export interface CustomThemeLayerMeta {
  readonly key: CustomThemeLayerKey
  readonly label: string
  readonly hint: string
}

export const CUSTOM_THEME_LAYERS: readonly CustomThemeLayerMeta[] = [
  {
    key: 'paper',
    label: bi('Main canvas', '主画布'),
    hint: bi('Chat and reading background', '对话与阅读区背景底色'),
  },
  {
    key: 'frame',
    label: bi('Sidebar frame', '侧栏结构'),
    hint: bi('Session sidebar and structural edges', '左侧会话栏与结构边缘'),
  },
  {
    key: 'raised',
    label: bi('Raised surfaces', '浮起控件'),
    hint: bi('Inputs, dialogs and cards', '输入框、弹窗与卡片表面'),
  },
  {
    key: 'userBubble',
    label: bi('User bubble', '用户气泡'),
    hint: bi('User message background', '用户消息气泡底色'),
  },
  {
    key: 'accent',
    label: bi('Accent color', '品牌主色'),
    hint: bi('Primary buttons, focus and active states', '主按钮、焦点与激活态'),
  },
  {
    key: 'ink',
    label: bi('Text color', '正文墨色'),
    hint: bi('Body, title and secondary text base', '正文、标题与次级文字基底'),
  },
] as const

export type CustomThemeSlot = Partial<Record<CustomThemeLayerKey, string>>

export interface CustomThemeConfig {
  readonly enabled: boolean
  readonly light: CustomThemeSlot
  readonly dark: CustomThemeSlot
}

export interface CustomThemeStarter {
  readonly id: string
  readonly name: string
  readonly light: CustomThemeSlot
  readonly dark: CustomThemeSlot
}

export const EMPTY_CUSTOM_THEME: CustomThemeConfig = {
  enabled: false,
  light: {},
  dark: {},
}

/** Curated contrast-verified multi-layer starting points users can tweak freely. */
export const CUSTOM_THEME_STARTERS: readonly CustomThemeStarter[] = [
  {
    id: 'nordic-slate',
    name: bi('Nordic stone blue', '北欧岩蓝'),
    light: {
      paper: '#f6f8fb',
      frame: '#edf1f7',
      raised: '#ffffff',
      userBubble: '#e6edf6',
      accent: '#2c5d8f',
      ink: '#1f2937',
    },
    dark: {
      paper: '#171d26',
      frame: '#11161e',
      raised: '#202835',
      userBubble: '#253040',
      accent: '#7aa9dc',
      ink: '#d7e0ec',
    },
  },
  {
    id: 'pine-ink',
    name: bi('Pine ink', '松烟青墨'),
    light: {
      paper: '#f6f8f6',
      frame: '#edf2ee',
      raised: '#ffffff',
      userBubble: '#e6efe8',
      accent: '#256c4f',
      ink: '#1e2b24',
    },
    dark: {
      paper: '#161f1b',
      frame: '#101714',
      raised: '#1f2b26',
      userBubble: '#24332d',
      accent: '#6cc99e',
      ink: '#d5e2db',
    },
  },
  {
    id: 'rose-stone',
    name: bi('Twilight rose', '暮雾玫瑰'),
    light: {
      paper: '#fbf7f8',
      frame: '#f4ecee',
      raised: '#ffffff',
      userBubble: '#f0e3e7',
      accent: '#a2415c',
      ink: '#2d2226',
    },
    dark: {
      paper: '#21191d',
      frame: '#191316',
      raised: '#2b2126',
      userBubble: '#33262c',
      accent: '#e28aa3',
      ink: '#e4d6da',
    },
  },
] as const

const HEX6_RE = /^#[0-9a-f]{6}$/i
const HEX3_RE = /^#[0-9a-f]{3}$/i

/** Normalizes `#rgb`, `rgb`, `#rrggbb`, or `rrggbb` into lowercase `#rrggbb`; returns null if invalid. */
export function normalizeHexColor(input: string): string | null {
  const trimmed = input.trim()
  if (!trimmed) return null
  const prefixed = trimmed.startsWith('#') ? trimmed : `#${trimmed}`
  if (HEX6_RE.test(prefixed)) return prefixed.toLowerCase()
  if (HEX3_RE.test(prefixed)) {
    const [, r, g, b] = prefixed
    return `#${r}${r}${g}${g}${b}${b}`.toLowerCase()
  }
  return null
}

function hexChannels(hex: string): [number, number, number] {
  return [
    Number.parseInt(hex.slice(1, 3), 16) / 255,
    Number.parseInt(hex.slice(3, 5), 16) / 255,
    Number.parseInt(hex.slice(5, 7), 16) / 255,
  ]
}

/** WCAG 2.1 relative luminance for opaque `#rrggbb`. */
export function relativeLuminance(hex: string): number {
  const [r, g, b] = hexChannels(hex).map((c) =>
    c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4,
  )
  return 0.2126 * r + 0.7152 * g + 0.0722 * b
}

/** WCAG 2.1 contrast ratio between two opaque `#rrggbb` colors. */
export function contrastRatio(hexA: string, hexB: string): number {
  const lumA = relativeLuminance(hexA)
  const lumB = relativeLuminance(hexB)
  const high = Math.max(lumA, lumB)
  const low = Math.min(lumA, lumB)
  return (high + 0.05) / (low + 0.05)
}

function sanitizeSlot(raw: unknown): CustomThemeSlot {
  if (!raw || typeof raw !== 'object') return {}
  const record = raw as Record<string, unknown>
  const out: Partial<Record<CustomThemeLayerKey, string>> = {}
  for (const key of CUSTOM_THEME_LAYER_KEYS) {
    const val = record[key]
    if (typeof val === 'string') {
      const normalized = normalizeHexColor(val)
      if (normalized) out[key] = normalized
    }
  }
  return out
}

export function sanitizeCustomThemeConfig(raw: unknown): CustomThemeConfig {
  if (!raw || typeof raw !== 'object') return EMPTY_CUSTOM_THEME
  const record = raw as Record<string, unknown>
  return {
    enabled: Boolean(record.enabled),
    light: sanitizeSlot(record.light),
    dark: sanitizeSlot(record.dark),
  }
}

export function hasAnySlotOverrides(slot: CustomThemeSlot): boolean {
  for (const key of CUSTOM_THEME_LAYER_KEYS) {
    if (slot[key]) return true
  }
  return false
}

/** Nudges `fg` toward `target` (black or white) until it reaches `minRatio` against `bg`. */
function ensureContrastAgainst(
  fg: string,
  bg: string,
  minRatio: number,
  preferLightTarget: boolean,
): string {
  if (contrastRatio(fg, bg) >= minRatio) return fg
  const primaryTarget = preferLightTarget ? '#ffffff' : '#111110'
  const fallbackTarget = preferLightTarget ? '#111110' : '#ffffff'
  const target =
    contrastRatio(primaryTarget, bg) >= contrastRatio(fallbackTarget, bg)
      ? primaryTarget
      : fallbackTarget

  let lo = 0
  let hi = 1
  let best = target
  for (let i = 0; i < 12; i += 1) {
    const mid = (lo + hi) / 2
    const candidate = mixSrgb(target, fg, mid)
    if (contrastRatio(candidate, bg) >= minRatio) {
      best = candidate
      hi = mid
    } else {
      lo = mid
    }
  }
  return best
}

function pickHighContrastOnSolid(solidHex: string): {
  readonly solid: string
  readonly onSolid: string
} {
  const whiteRatio = contrastRatio('#ffffff', solidHex)
  const darkRatio = contrastRatio('#141413', solidHex)
  if (whiteRatio >= 4.5 && whiteRatio >= darkRatio) {
    return { solid: solidHex, onSolid: '#ffffff' }
  }
  if (darkRatio >= 4.5) {
    return { solid: solidHex, onSolid: '#141413' }
  }
  // Mid-tone accent where neither pure white nor pure dark reaches 4.5:1:
  // nudge solid slightly along the winning direction so button labels stay AA-compliant.
  const preferWhite = whiteRatio >= darkRatio
  const onSolid = preferWhite ? '#ffffff' : '#141413'
  const solid = ensureContrastAgainst(solidHex, onSolid, 4.55, !preferWhite)
  return { solid, onSolid }
}

function deriveTypographyInks(
  base: PaletteTokens,
  clean: CustomThemeSlot,
  paper: string,
  paperIsDark: boolean,
): { readonly title: string; readonly ink: string; readonly muted: string } {
  const ink = clean.ink ?? base.ink
  let title = base.title
  if (clean.ink) {
    title = mixSrgb(paperIsDark ? '#ffffff' : '#000000', ink, paperIsDark ? 0.28 : 0.35)
  } else if (clean.paper) {
    title = ensureContrastAgainst(base.title, paper, 7.0, paperIsDark)
  }
  const muted =
    clean.ink || clean.paper
      ? ensureContrastAgainst(mixSrgb(paper, ink, 0.32), paper, 4.55, paperIsDark)
      : base.muted
  return { title, ink, muted }
}

function deriveSurfaces(
  base: PaletteTokens,
  appearance: Appearance,
  clean: CustomThemeSlot,
  paper: string,
  paperIsDark: boolean,
): {
  readonly frame: string
  readonly raised: string
  readonly userBubble: string
  readonly title: string
  readonly ink: string
  readonly muted: string
} {
  const isLight = appearance === 'light'
  const frame =
    clean.frame ?? (clean.paper ? mixSrgb('#000000', paper, isLight ? 0.045 : 0.24) : base.frame)
  const raised =
    clean.raised ??
    (clean.paper ? mixSrgb('#ffffff', paper, paperIsDark ? 0.06 : 0.78) : base.raised)
  const bubbleTint = paperIsDark ? '#ffffff' : '#000000'
  const bubbleRatio = paperIsDark ? 0.08 : 0.045
  const userBubble =
    clean.userBubble ?? (clean.paper ? mixSrgb(bubbleTint, paper, bubbleRatio) : base.userBubble)
  return {
    frame,
    raised,
    userBubble,
    ...deriveTypographyInks(base, clean, paper, paperIsDark),
  }
}

function deriveBrandAndSelection(
  base: PaletteTokens,
  appearance: Appearance,
  clean: CustomThemeSlot,
  paper: string,
  paperIsDark: boolean,
  tint: string,
): {
  readonly accent: string
  readonly solid: string
  readonly onSolid: string
  readonly solidHover: string
  readonly solidPress: string
  readonly picked: string
  readonly hit: string
  readonly ring: string
} {
  const accent = clean.accent ?? base.accent
  const solidSeed = clean.accent
    ? appearance === 'light'
      ? mixSrgb('#000000', accent, 0.1)
      : accent
    : base.solid
  const { solid, onSolid } = clean.accent
    ? pickHighContrastOnSolid(solidSeed)
    : { solid: base.solid, onSolid: base.onSolid }

  const shiftDir = onSolid === '#ffffff' ? '#000000' : '#ffffff'
  const solidHover = ensureContrastAgainst(
    mixSrgb(shiftDir, solid, 0.1),
    onSolid,
    4.5,
    onSolid !== '#ffffff',
  )
  const solidPress = ensureContrastAgainst(
    mixSrgb(shiftDir, solid, 0.2),
    onSolid,
    4.5,
    onSolid !== '#ffffff',
  )

  const picked = clean.accent
    ? mixSrgb(accent, paper, paperIsDark ? 0.16 : 0.1)
    : mixSrgb(tint, paper, paperIsDark ? 0.08 : 0.06)
  const hit = mixSrgb(accent, paper, paperIsDark ? 0.34 : 0.22)
  const ring = `${accent}47`
  return { accent, solid, onSolid, solidHover, solidPress, picked, hit, ring }
}

function deriveHudChannels(
  base: PaletteTokens,
  clean: CustomThemeSlot,
  paper: string,
  accent: string,
  paperIsDark: boolean,
): {
  readonly hudModel: string
  readonly hudContext: string
  readonly hudCache: string
  readonly hudCacheBg: string
  readonly hudQuota: string
} {
  const hudModel = clean.accent
    ? ensureContrastAgainst(accent, paper, 4.55, paperIsDark)
    : clean.paper
      ? ensureContrastAgainst(base.hudModel, paper, 4.55, paperIsDark)
      : base.hudModel
  if (!clean.paper) {
    return {
      hudModel,
      hudContext: base.hudContext,
      hudCache: base.hudCache,
      hudCacheBg: base.hudCacheBg,
      hudQuota: base.hudQuota,
    }
  }
  const hudContext = ensureContrastAgainst(base.hudContext, paper, 4.55, paperIsDark)
  const hudCache = ensureContrastAgainst(base.hudCache, paper, 4.55, paperIsDark)
  const hudCacheBg = mixSrgb(hudCache, paper, paperIsDark ? 0.16 : 0.1)
  const hudQuota = ensureContrastAgainst(base.hudQuota, paper, 4.55, paperIsDark)
  return { hudModel, hudContext, hudCache, hudCacheBg, hudQuota }
}

/**
 * Compiles a complete `PaletteTokens` table from a base preset + sparse layer overrides.
 * All dependent interaction fills, borders, selection highlights, and readable button
 * foregrounds are derived deterministically.
 */
export function compileThemeTokens(
  base: PaletteTokens,
  appearance: Appearance,
  overrides: CustomThemeSlot,
): PaletteTokens {
  const clean = sanitizeSlot(overrides)
  if (!hasAnySlotOverrides(clean)) return base

  const paper = clean.paper ?? base.paper
  const paperIsDark = relativeLuminance(paper) < 0.25
  const tint = paperIsDark ? '#f5f4f0' : '#1c1b19'

  const surfaces = deriveSurfaces(base, appearance, clean, paper, paperIsDark)
  const brand = deriveBrandAndSelection(base, appearance, clean, paper, paperIsDark, tint)
  const hud = deriveHudChannels(base, clean, paper, brand.accent, paperIsDark)

  const hoverOnFrame = mixSrgb(tint, surfaces.frame, 0.05)
  const pressOnFrame = mixSrgb(tint, surfaces.frame, 0.1)
  const hoverOnPaper = mixSrgb(tint, paper, 0.05)
  const pressOnPaper = mixSrgb(tint, paper, 0.1)
  const hoverOnRaised = mixSrgb(tint, surfaces.raised, 0.05)
  const pressOnRaised = mixSrgb(tint, surfaces.raised, 0.1)

  const line = mixSrgb(tint, paper, paperIsDark ? 0.11 : 0.09)
  const edge = mixSrgb(tint, paper, paperIsDark ? 0.2 : 0.17)
  const box = ensureContrastAgainst(
    mixSrgb(tint, paper, paperIsDark ? 0.46 : 0.48),
    paper,
    3.05,
    paperIsDark,
  )

  return {
    ...base,
    ...surfaces,
    ...brand,
    ...hud,
    paper,
    tint,
    line,
    edge,
    box,
    hoverOnFrame,
    pressOnFrame,
    hoverOnPaper,
    pressOnPaper,
    hoverOnRaised,
    pressOnRaised,
    activeRow: hoverOnPaper,
    selectedActiveRow: mixSrgb(tint, brand.picked, 0.04),
    segmentActive: paperIsDark ? edge : surfaces.raised,
  }
}

export interface ContrastAuditReport {
  readonly inkOnPaper: number
  readonly mutedOnPaper: number
  readonly onSolidOnSolid: number
  readonly accentOnPaper: number
  readonly overall: 'pass' | 'warn' | 'fail'
  readonly issues: readonly string[]
}

export function auditThemeContrast(tokens: PaletteTokens): ContrastAuditReport {
  const inkOnPaper = contrastRatio(tokens.ink, tokens.paper)
  const mutedOnPaper = contrastRatio(tokens.muted, tokens.paper)
  const onSolidOnSolid = contrastRatio(tokens.onSolid, tokens.solid)
  const accentOnPaper = contrastRatio(tokens.accent, tokens.paper)

  const issues: string[] = []
  if (inkOnPaper < 4.5) {
    issues.push(
      bi(
        `Text-to-canvas contrast ${inkOnPaper.toFixed(1)}:1 (recommended ≥ 4.5:1)`,
        `正文墨色与主画布对比度 ${inkOnPaper.toFixed(1)}:1（建议 ≥ 4.5:1）`,
      ),
    )
  }
  if (mutedOnPaper < 4.5) {
    issues.push(
      bi(
        `Secondary text-to-canvas contrast ${mutedOnPaper.toFixed(1)}:1 (recommended ≥ 4.5:1)`,
        `辅助文字与主画布对比度 ${mutedOnPaper.toFixed(1)}:1（建议 ≥ 4.5:1）`,
      ),
    )
  }
  if (onSolidOnSolid < 4.5) {
    issues.push(
      bi(
        `Primary button text contrast ${onSolidOnSolid.toFixed(1)}:1 (recommended ≥ 4.5:1)`,
        `主按钮文字对比度 ${onSolidOnSolid.toFixed(1)}:1（建议 ≥ 4.5:1）`,
      ),
    )
  }
  if (accentOnPaper < 3.0) {
    issues.push(
      bi(
        `Accent-to-canvas contrast ${accentOnPaper.toFixed(1)}:1 (recommended ≥ 3.0:1)`,
        `品牌主色与主画布对比度 ${accentOnPaper.toFixed(1)}:1（建议 ≥ 3.0:1）`,
      ),
    )
  }

  const overall: 'pass' | 'warn' | 'fail' =
    inkOnPaper < 4.5 || onSolidOnSolid < 4.5 ? 'fail' : issues.length > 0 ? 'warn' : 'pass'

  return {
    inkOnPaper,
    mutedOnPaper,
    onSolidOnSolid,
    accentOnPaper,
    overall,
    issues,
  }
}

/**
 * Automatically adjusts failing text/accent seeds in a custom slot so the compiled
 * theme satisfies WCAG 2.1 AA while preserving the user's chosen surface colors.
 */
export function autoFixThemeSlot(
  base: PaletteTokens,
  appearance: Appearance,
  slot: CustomThemeSlot,
): CustomThemeSlot {
  const clean = sanitizeSlot(slot)
  const compiled = compileThemeTokens(base, appearance, clean)
  const paperIsDark = relativeLuminance(compiled.paper) < 0.25
  const next: Partial<Record<CustomThemeLayerKey, string>> = { ...clean }

  if (contrastRatio(compiled.ink, compiled.paper) < 4.5) {
    next.ink = ensureContrastAgainst(compiled.ink, compiled.paper, 7.0, paperIsDark)
  }
  if (contrastRatio(compiled.accent, compiled.paper) < 3.0) {
    next.accent = ensureContrastAgainst(compiled.accent, compiled.paper, 3.6, paperIsDark)
  }
  return next
}

/** Exact mapping from compiled `PaletteTokens` to `:root` CSS custom properties in `app.css`. */
export const CUSTOM_CSS_VAR_MAP: ReadonlyArray<
  readonly [cssVar: string, tokenKey: Exclude<keyof PaletteTokens, 'syntax'>]
> = [
  ['--ui-frame', 'frame'],
  ['--ui-paper', 'paper'],
  ['--ui-raised', 'raised'],
  ['--ui-user-bubble', 'userBubble'],
  ['--ui-title', 'title'],
  ['--ui-ink', 'ink'],
  ['--ui-muted', 'muted'],
  ['--ui-line', 'line'],
  ['--ui-edge', 'edge'],
  ['--ui-box', 'box'],
  ['--ui-picked', 'picked'],
  ['--ui-hit', 'hit'],
  ['--ui-accent', 'accent'],
  ['--ui-solid', 'solid'],
  ['--ui-on-solid', 'onSolid'],
  ['--ui-hover-frame', 'hoverOnFrame'],
  ['--ui-press-frame', 'pressOnFrame'],
  ['--ui-hover-paper', 'hoverOnPaper'],
  ['--ui-press-paper', 'pressOnPaper'],
  ['--ui-hover-raised', 'hoverOnRaised'],
  ['--ui-press-raised', 'pressOnRaised'],
  ['--ui-solid-hover', 'solidHover'],
  ['--ui-solid-press', 'solidPress'],
  ['--ui-segment-active', 'segmentActive'],
  ['--ui-hud-model', 'hudModel'],
  ['--ui-hud-context', 'hudContext'],
  ['--ui-hud-cache', 'hudCache'],
  ['--ui-hud-cache-bg', 'hudCacheBg'],
  ['--ui-hud-quota', 'hudQuota'],
] as const

export function exportCustomThemeJson(config: CustomThemeConfig): string {
  return JSON.stringify(
    {
      schema: 'minar-ui.custom-theme.v1',
      enabled: config.enabled,
      light: sanitizeSlot(config.light),
      dark: sanitizeSlot(config.dark),
    },
    null,
    2,
  )
}

export function parseCustomThemeJson(
  text: string,
):
  | { readonly ok: true; readonly config: CustomThemeConfig }
  | { readonly ok: false; readonly error: string } {
  let parsed: unknown
  try {
    parsed = JSON.parse(text)
  } catch {
    return {
      ok: false,
      error: bi('Invalid JSON. Check brackets and quotes.', 'JSON 格式无效，请检查括号与引号。'),
    }
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    return {
      ok: false,
      error: bi('Theme configuration must be a JSON object.', '主题配置必须是 JSON 对象。'),
    }
  }
  const obj = parsed as Record<string, unknown>
  const light = sanitizeSlot(obj.light)
  const dark = sanitizeSlot(obj.dark)
  // Also allow flat single-layer import `{ paper: "...", accent: "..." }` applied to both slots
  const flat = sanitizeSlot(obj)
  if (!hasAnySlotOverrides(light) && !hasAnySlotOverrides(dark) && !hasAnySlotOverrides(flat)) {
    return {
      ok: false,
      error: bi(
        'No valid hexadecimal color found (paper / frame / raised / userBubble / accent / ink).',
        '未找到有效的十六进制色值（支持 paper / frame / raised / userBubble / accent / ink）。',
      ),
    }
  }
  return {
    ok: true,
    config: {
      enabled: true,
      light: hasAnySlotOverrides(light) ? light : flat,
      dark: hasAnySlotOverrides(dark) ? dark : flat,
    },
  }
}
