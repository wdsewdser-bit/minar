import { bi } from './i18n.ts'
/**
 * Minar NSH visual design tokens — pure TypeScript with zero NSH runtime imports
 * so both Node contrast tests (`node --test`) and NSH TSX components can import
 * this module directly.
 *
 * Dual-personality & Color Science discipline:
 * - Claude: warm parchment & stone surfaces, terracotta brand CTA, editorial Serif
 *   prose voice (optional Sans fallback), rounded-rect (`8px`) primary CTAs.
 * - ChatGPT: strictly zero-chroma (`R === G === B`) structural/chrome surfaces,
 *   crisp Sans voice throughout, full-pill (`9999px`) CTAs & composer.
 * - Anti-`fizzy_lake` dark-mode discipline:
 *   1. Sidebar (`frame`) is ALWAYS strictly darker than canvas (`paper`) (`ΔL > 0`).
 *   2. Dark primary ink stays in the 10:1–13.5:1 anti-halation comfort window.
 *   3. `muted` stays clearly subordinate to `ink` (`>= 2.0:1` separation) while
 *      still passing WCAG AA (`>= 4.5:1`) on every surface it appears on.
 *   4. Interactive hover/press fills are pre-mixed opaque `#rrggbb` values so
 *      DirectWrite / browser subpixel antialiasing never shimmers.
 */

export const PALETTES = [
  { id: 'claude', name: 'Claude' },
  { id: 'chatgpt', name: 'ChatGPT' },
] as const

export const MODES = [
  { id: 'system', name: bi('Same as the system', '跟随系统') },
  { id: 'light', name: bi('Light', '浅色') },
  { id: 'dark', name: bi('Dark', '深色') },
] as const

export const PROSE_FONTS = [
  { id: 'serif', name: bi('Serif', '衬线') },
  { id: 'sans', name: bi('Sans-serif', '无衬线') },
] as const

export type PaletteId = (typeof PALETTES)[number]['id']
export type ModeId = (typeof MODES)[number]['id']
export type ProseFontId = (typeof PROSE_FONTS)[number]['id']
export type Appearance = 'light' | 'dark'

export function isPaletteId(value: unknown): value is PaletteId {
  return value === 'claude' || value === 'chatgpt'
}

export function isModeId(value: unknown): value is ModeId {
  return value === 'system' || value === 'light' || value === 'dark'
}

export function isProseFontId(value: unknown): value is ProseFontId {
  return value === 'serif' || value === 'sans'
}

/** Code syntax palette matching NSH / GPUI Kit's 8 highlight token keys. */
export interface SyntaxTokens {
  readonly comment: string
  readonly keyword: string
  readonly string: string
  readonly number: string
  readonly title: string
  readonly attribute: string
  readonly type: string
  readonly operator: string
}

export interface PaletteTokens {
  // ── 3-layer surface hierarchy (recessed sidebar -> calm canvas -> elevated controls) ──
  /** Recessed sidebar & navigation rail surface (always darker than `paper`). */
  readonly frame: string
  /** Primary document reading surface. */
  readonly paper: string
  /** Elevated controls, composer, inputs, popovers, toasts. */
  readonly raised: string
  /** Soft borderless surface for user message bubbles. */
  readonly userBubble: string

  // ── Typography inks ──
  /** Headings, strong labels, active items, selected text. */
  readonly title: string
  /** Primary reading body text. */
  readonly ink: string
  /** Metadata, timestamps, secondary icons, placeholders. */
  readonly muted: string

  // ── Structural borders ──
  /** Whisper-thin hairlines, pane seams, horizontal row dividers. */
  readonly line: string
  /** Input strokes, scrollbar thumb, dark-mode segmented active pill. */
  readonly edge: string
  /** Checkbox border & graphical control boundary (>= 3:1). */
  readonly box: string

  // ── Selection, search & brand accents ──
  /** Selected list row surface. */
  readonly picked: string
  /** Base tint hue used to derive solid hover/press surface mixes. */
  readonly tint: string
  /** Search match & text selection highlight surface. */
  readonly hit: string
  /** Focus outline, active nav icon, brand highlight (>= 3:1). */
  readonly accent: string
  /** Primary solid CTA fill & checked checkbox fill. */
  readonly solid: string
  /** Foreground text/glyphs on `solid`, `solidHover`, `solidPress` (>= 4.5:1). */
  readonly onSolid: string
  /** Error/destructive text & destructive button fill. */
  readonly bad: string

  // ── Pre-mixed opaque solid interaction surfaces (zero AA shimmer) ──
  /** 5% tint over `frame` — sidebar item hover, badges on frame. */
  readonly hoverOnFrame: string
  /** 10% tint over `frame` — active sidebar item, segmented track on frame. */
  readonly pressOnFrame: string
  /** 5% tint over `paper` — ghost button hover, recessed code/quote block. */
  readonly hoverOnPaper: string
  /** 10% tint over `paper` — ghost button active, segmented track on paper. */
  readonly pressOnPaper: string
  /** 5% tint over `raised` — default bordered button hover. */
  readonly hoverOnRaised: string
  /** 10% tint over `raised` — default bordered button active. */
  readonly pressOnRaised: string
  /** 5% tint over `paper` — active/hovered list row (solid fill). */
  readonly activeRow: string
  /** 4% tint over `picked` — active/hovered selected list row (solid fill). */
  readonly selectedActiveRow: string
  /** Primary CTA hover fill (WCAG >= 4.5 with `onSolid`). */
  readonly solidHover: string
  /** Primary CTA pressed fill (WCAG >= 4.5 with `onSolid`). */
  readonly solidPress: string
  /** Destructive CTA hover fill (WCAG >= 4.5 with `paper`). */
  readonly badHover: string
  /** Soft solid error/failed banner & badge fill (WCAG >= 4.5 with `bad`). */
  readonly badBg: string
  /** Active pill inside segmented control (`raised` in light, `edge` in dark). */
  readonly segmentActive: string
  /** 28% `accent` translucent focus ring halo (`#rrggbbaa`). */
  readonly ring: string
  /** Modal / drawer backdrop scrim (`#rrggbbaa`). */
  readonly scrim: string

  // ── Semantic Status 1: Attention / Approval (amber) ──
  /** Attention dot/icon/indicator accent (>= 3:1). */
  readonly attn: string
  /** Solid subtle amber surface for single-layer approval banners & waiting badges. */
  readonly attnBg: string
  /** Amber hairline border for approval cards (>= 3:1 on paper/raised/attnBg). */
  readonly attnBorder: string
  /** High-contrast amber text (>= 4.5:1 on paper/raised/attnBg). */
  readonly attnText: string

  // ── Semantic Status 2: Diff (green & red) ──
  /** Diff added text/sign/gutter foreground (>= 4.5:1). */
  readonly diffAdd: string
  /** Solid added line background. */
  readonly diffAddBg: string
  /** Solid stronger intra-line added word highlight background. */
  readonly diffAddWordBg: string
  /** Diff deleted text/sign/gutter foreground (>= 4.5:1). */
  readonly diffDel: string
  /** Solid deleted line background. */
  readonly diffDelBg: string
  /** Solid stronger intra-line deleted word highlight background. */
  readonly diffDelWordBg: string

  // ── Semantic Status 3: Running / OK (teal & green) ──
  /** Completed/healthy foreground text & icon (>= 4.5:1). */
  readonly ok: string
  /** Solid subtle green status pill/banner background. */
  readonly okBg: string
  /** Active agent/tool execution foreground text & indicator (>= 4.5:1). */
  readonly running: string
  /** Solid subtle teal status pill/banner background. */
  readonly runningBg: string

  // ── Semantic Status 4: Theme-Calibrated Statusline HUD Channels (>= 4.5:1 on paper) ──
  /** HUD Channel 1: active model & effort identity. */
  readonly hudModel: string
  /** HUD Channel 2: context usage ring & readout. */
  readonly hudContext: string
  /** HUD Channel 3: prompt cache hit rate & live warmth. */
  readonly hudCache: string
  /** Subtle solid wash behind the cache TTL badge. */
  readonly hudCacheBg: string
  /** HUD Channel 4: subscription quota window bars & percentages. */
  readonly hudQuota: string

  // ── Semantic Status 5: Code Syntax ──
  readonly syntax: SyntaxTokens
}

/**
 * Every structural/chrome token key on `PaletteTokens` that must stay strictly
 * zero-chroma (`R === G === B`) in the ChatGPT palette.
 */
export const CHATGPT_CHROME_TOKENS = [
  'frame',
  'paper',
  'raised',
  'userBubble',
  'title',
  'ink',
  'muted',
  'line',
  'edge',
  'box',
  'picked',
  'tint',
  'hit',
  'accent',
  'solid',
  'onSolid',
  'hoverOnFrame',
  'pressOnFrame',
  'hoverOnPaper',
  'pressOnPaper',
  'hoverOnRaised',
  'pressOnRaised',
  'activeRow',
  'selectedActiveRow',
  'solidHover',
  'solidPress',
  'segmentActive',
  'ring',
  'scrim',
] as const

export type ChatGptChromeTokenKey = (typeof CHATGPT_CHROME_TOKENS)[number]

/** Claude neutral surfaces & typography keys that preserve consistent warm bias (`R >= G >= B`). */
export const CLAUDE_WARM_TOKENS = [
  'frame',
  'paper',
  'userBubble',
  'title',
  'ink',
  'muted',
  'line',
  'edge',
  'box',
  'picked',
] as const

/** Linear sRGB channel mix matching CSS `color-mix(in srgb, fg (ratio*100)%, bg)`. */
export function mixSrgb(foregroundHex: string, backgroundHex: string, ratio: number): string {
  const parse = (hex: string): [number, number, number] => [
    Number.parseInt(hex.slice(1, 3), 16),
    Number.parseInt(hex.slice(3, 5), 16),
    Number.parseInt(hex.slice(5, 7), 16),
  ]
  const [fr, fg, fb] = parse(foregroundHex)
  const [br, bg, bb] = parse(backgroundHex)
  const r = Math.round(fr * ratio + br * (1 - ratio))
  const g = Math.round(fg * ratio + bg * (1 - ratio))
  const b = Math.round(fb * ratio + bb * (1 - ratio))
  return `#${r.toString(16).padStart(2, '0')}${g.toString(16).padStart(2, '0')}${b.toString(16).padStart(2, '0')}`
}

export const PALETTE_TOKENS: Record<PaletteId, Record<Appearance, PaletteTokens>> = {
  claude: {
    light: {
      // Claude Desktop Light: crisp warm alabaster canvas (OKLCH C <= 0.008),
      // architectural neutral-warm stone sidebar, zero brown tint contamination,
      // authentic Anthropic terracotta reserved strictly for <= 3% brand accents.
      frame: '#f4f3ef',
      paper: '#faf9f7',
      raised: '#ffffff',
      userBubble: '#efeee9',
      title: '#161614',
      ink: '#2e2d2a',
      muted: '#615f5a',
      line: '#e8e6e1',
      edge: '#d7d5cf',
      box: '#817f79',
      picked: '#eeede8',
      tint: '#1c1b19',
      hit: '#f0d9ce',
      accent: '#c96442',
      solid: '#b55231',
      onSolid: '#ffffff',
      bad: '#a83220',

      // Solid pre-mixed interaction surfaces (mixed toward warm charcoal #1c1b19, never brown)
      hoverOnFrame: '#e9e8e4',
      pressOnFrame: '#deddda',
      hoverOnPaper: '#efeeec',
      pressOnPaper: '#e4e3e1',
      hoverOnRaised: '#f4f4f4',
      pressOnRaised: '#e8e8e8',
      activeRow: '#efeeec',
      selectedActiveRow: '#e6e5e0',
      solidHover: '#a14628',
      solidPress: '#8e3c22',
      badHover: '#932a1a',
      badBg: '#fbece9',
      segmentActive: '#ffffff',
      ring: '#c9644247',
      scrim: '#16161447',

      // Minar semantic status groups
      attn: '#9a5b08',
      attnBg: '#faf1de',
      attnBorder: '#b47318',
      attnText: '#7c4704',

      diffAdd: '#1b693f',
      diffAddBg: '#eaf5ed',
      diffAddWordBg: '#cfe9d7',
      diffDel: '#a83220',
      diffDelBg: '#fbece9',
      diffDelWordBg: '#f4cfc8',

      ok: '#1b693f',
      okBg: '#eaf5ed',
      running: '#0f6a63',
      runningBg: '#e7f4f2',

      // Editorial mineral HUD channels: terracotta · slate-blue · botanical sage · sandstone ochre
      hudModel: '#a84828',
      hudContext: '#2f5d7c',
      hudCache: '#246b4c',
      hudCacheBg: '#eaf1ed',
      hudQuota: '#8c5611',

      syntax: {
        comment: '#615f5a',
        keyword: '#a14023',
        string: '#1b693f',
        number: '#8a520a',
        title: '#6d3b8e',
        attribute: '#7c4d24',
        type: '#0f6a63',
        operator: '#a14023',
      },
    },
    dark: {
      // Claude Desktop Dark: clean warm charcoal (OKLCH C <= 0.008), deeply recessed
      // sidebar (#181817 < #21201e), anti-halation ink (~11.2:1), crisp muted hierarchy.
      frame: '#181817',
      paper: '#21201e',
      raised: '#2a2927',
      userBubble: '#2e2d2a',
      title: '#efede8',
      ink: '#d9d6cf',
      muted: '#aba8a1',
      line: '#2f2e2b',
      edge: '#43413d',
      box: '#89867f',
      picked: '#2e2c28',
      tint: '#f5f4f0',
      hit: '#573e33',
      accent: '#e28360',
      solid: '#d97757',
      onSolid: '#181817',
      bad: '#ff9f8c',

      // Solid pre-mixed interaction surfaces (mixed toward warm off-white #f5f4f0)
      hoverOnFrame: '#232322',
      pressOnFrame: '#2e2e2d',
      hoverOnPaper: '#2c2b29',
      pressOnPaper: '#363533',
      hoverOnRaised: '#343331',
      pressOnRaised: '#3e3d3b',
      activeRow: '#2c2b29',
      selectedActiveRow: '#363430',
      solidHover: '#e18668',
      solidPress: '#e8957a',
      badHover: '#ff8b74',
      badBg: '#311e1b',
      segmentActive: '#43413d',
      ring: '#e2836047',
      scrim: '#0000008c',

      // Minar semantic status groups
      attn: '#f0b44c',
      attnBg: '#2b2316',
      attnBorder: '#a47729',
      attnText: '#f6c970',

      diffAdd: '#76dca6',
      diffAddBg: '#18281f',
      diffAddWordBg: '#223f2f',
      diffDel: '#ff9f8c',
      diffDelBg: '#311e1b',
      diffDelWordBg: '#492923',

      ok: '#76dca6',
      okBg: '#18281f',
      running: '#62d6c4',
      runningBg: '#162927',

      // Luminous warm mineral HUD channels: coral-clay · slate-sky · botanical sage · sand gold
      hudModel: '#e58865',
      hudContext: '#8cb8e0',
      hudCache: '#7ecfa7',
      hudCacheBg: '#1c2b23',
      hudQuota: '#e6b96a',

      syntax: {
        comment: '#a29f97',
        keyword: '#ee9878',
        string: '#84dea9',
        number: '#f2c16b',
        title: '#d1a8f5',
        attribute: '#e2b992',
        type: '#6cd8c8',
        operator: '#ee9878',
      },
    },
  },
  chatgpt: {
    light: {
      // ChatGPT / Codex Desktop Light (strict zero-chroma chrome)
      frame: '#f9f9f9',
      paper: '#ffffff',
      raised: '#ffffff',
      userBubble: '#f4f4f4',
      title: '#0d0d0d',
      ink: '#212121',
      muted: '#616161',
      line: '#ebebeb',
      edge: '#d8d8d8',
      box: '#8a8a8a',
      picked: '#f1f1f1',
      tint: '#000000',
      hit: '#d9d9d9',
      accent: '#454545',
      solid: '#0d0d0d',
      onSolid: '#ffffff',
      bad: '#b3261e',

      // Solid pre-mixed interaction surfaces (strict zero-chroma chrome)
      hoverOnFrame: '#ededed',
      pressOnFrame: '#e0e0e0',
      hoverOnPaper: '#f2f2f2',
      pressOnPaper: '#e6e6e6',
      hoverOnRaised: '#f2f2f2',
      pressOnRaised: '#e6e6e6',
      activeRow: '#f2f2f2',
      selectedActiveRow: '#e7e7e7',
      solidHover: '#252525',
      solidPress: '#393939',
      badHover: '#9e2019',
      badBg: '#fceceb',
      segmentActive: '#ffffff',
      ring: '#45454547',
      scrim: '#0d0d0d47',

      // Minar semantic status groups
      attn: '#9a5b00',
      attnBg: '#fef5df',
      attnBorder: '#b5740f',
      attnText: '#7c4700',

      diffAdd: '#146c3a',
      diffAddBg: '#eaf7ef',
      diffAddWordBg: '#cdecd8',
      diffDel: '#b3261e',
      diffDelBg: '#fceceb',
      diffDelWordBg: '#f6d0ce',

      ok: '#146c3a',
      okBg: '#eaf7ef',
      running: '#0e6b66',
      runningBg: '#e7f5f4',

      // Precision architectural HUD channels: cobalt · teal-slate · emerald · amber-ochre
      hudModel: '#2454b5',
      hudContext: '#0e6773',
      hudCache: '#146c3a',
      hudCacheBg: '#eaf5ef',
      hudQuota: '#8f5400',

      syntax: {
        comment: '#616161',
        keyword: '#6f33c7',
        string: '#146c3a',
        number: '#945200',
        title: '#1d4ed8',
        attribute: '#7c3f00',
        type: '#0e6b66',
        operator: '#6f33c7',
      },
    },
    dark: {
      // ChatGPT / Codex Desktop Dark (strict zero-chroma chrome + anti-halation ink)
      frame: '#171717',
      paper: '#212121',
      raised: '#2b2b2b',
      userBubble: '#2f2f2f',
      title: '#ededed',
      ink: '#dcdcdc',
      muted: '#acacac',
      line: '#2f2f2f',
      edge: '#444444',
      box: '#868686',
      picked: '#2d2d2d',
      tint: '#ffffff',
      hit: '#525252',
      accent: '#d8d8d8',
      solid: '#ededed',
      onSolid: '#171717',
      bad: '#ffa79b',

      // Solid pre-mixed interaction surfaces (strict zero-chroma chrome)
      hoverOnFrame: '#232323',
      pressOnFrame: '#2e2e2e',
      hoverOnPaper: '#2c2c2c',
      pressOnPaper: '#373737',
      hoverOnRaised: '#363636',
      pressOnRaised: '#404040',
      activeRow: '#2c2c2c',
      selectedActiveRow: '#353535',
      solidHover: '#dcdcdc',
      solidPress: '#cccccc',
      badHover: '#ff9385',
      badBg: '#331f1f',
      segmentActive: '#444444',
      ring: '#d8d8d847',
      scrim: '#0000008c',

      // Minar semantic status groups
      attn: '#f5be4f',
      attnBg: '#312716',
      attnBorder: '#a87a25',
      attnText: '#fcd277',

      diffAdd: '#70e3a7',
      diffAddBg: '#182b21',
      diffAddWordBg: '#224331',
      diffDel: '#ffa79b',
      diffDelBg: '#331f1f',
      diffDelWordBg: '#4f2b2b',

      ok: '#70e3a7',
      okBg: '#182b21',
      running: '#5fd8cb',
      runningBg: '#172b29',

      // Precision luminous HUD channels: cobalt-sky · precision cyan-teal · OpenAI emerald · gold
      hudModel: '#84b6ff',
      hudContext: '#67d4dc',
      hudCache: '#6ee0a3',
      hudCacheBg: '#182b21',
      hudQuota: '#f0be5e',

      syntax: {
        comment: '#a3a3a3',
        keyword: '#c699ff',
        string: '#7ee3a8',
        number: '#f7c46c',
        title: '#8ab8ff',
        attribute: '#e6b88a',
        type: '#67dbd0',
        operator: '#c699ff',
      },
    },
  },
}

export function getPaletteTokens(palette: PaletteId, appearance: Appearance): PaletteTokens {
  return PALETTE_TOKENS[palette][appearance]
}

// ── Typography ───────────────────────────────────────────────────────────────

export const FONT_SANS =
  "'Inter', 'Noto Sans SC', 'PingFang SC', 'Segoe UI Variable Text', 'Microsoft YaHei UI', sans-serif"

/**
 * Unified Latin + CJK editorial serif voice for Claude assistant responses:
 * pairs Noto Serif + Noto Serif SC (matching stroke modulation, x-height, and
 * 400/500/600/700 weights) before falling back to Source Serif 4 / Georgia.
 */
export const FONT_SERIF =
  "'Noto Serif', 'Noto Serif SC', 'Source Serif 4', 'Songti SC', Georgia, serif"

export const FONT_MONO =
  "'JetBrains Mono', 'Cascadia Code', 'Cascadia Mono', Consolas, 'SF Mono', 'Noto Sans SC', 'PingFang SC', 'Microsoft YaHei UI', monospace"

/** String weight compatible with CSS `font-weight`. */
export type FontWeightToken = `${number}`

export interface WeightScale {
  readonly text: FontWeightToken
  readonly medium: FontWeightToken
  readonly strong: FontWeightToken
  readonly variable: {
    readonly text: number
    readonly medium: number
    readonly strong: number
  }
  readonly variationSettings: {
    readonly text: string
    readonly medium: string
    readonly strong: string
  }
}

/**
 * Standard integer weight scale (400 / 500 / 600) so static Latin + CJK font
 * families (Inter + Noto Sans SC, Noto Serif + Noto Serif SC) stay aligned
 * across every glyph without uneven weight snapping. Dark mode optical bloom
 * is controlled cleanly via antialiased smoothing + anti-halation ink luminance.
 */
export const WEIGHTS: Record<Appearance, WeightScale> = {
  light: {
    text: '400',
    medium: '500',
    strong: '600',
    variable: { text: 400, medium: 500, strong: 600 },
    variationSettings: {
      text: "'wght' 400",
      medium: "'wght' 500",
      strong: "'wght' 600",
    },
  },
  dark: {
    text: '400',
    medium: '500',
    strong: '600',
    variable: { text: 400, medium: 500, strong: 600 },
    variationSettings: {
      text: "'wght' 400",
      medium: "'wght' 500",
      strong: "'wght' 600",
    },
  },
}

export const FONT_SIZES = {
  xs: 11,
  sm: 12,
  ui: 13,
  body: 14,
  reading: 15,
  mono: 13,
  title: 15,
  heading: 20,
} as const

export const EASE = 'cubic-bezier(0.2, 0.8, 0.2, 1)' as const

// ── Layout Dimensions & Palette Morphology ───────────────────────────────────

export const SIDEBAR_WIDTH = 244
export const INSPECTOR_WIDTH = 400
export const PAPER_RADIUS = 10
export const CONTROL_RADIUS = 6
export const CARD_RADIUS = 8
export const COMPOSER_RADIUS = 16
export const PILL_RADIUS = 9999
export const TOOLBAR_HEIGHT = 44
export const READING_MAX_WIDTH = 740

export function getComposerRadius(palette: PaletteId): number {
  return palette === 'chatgpt' ? 24 : COMPOSER_RADIUS
}

export function getCtaRadius(palette: PaletteId): number {
  return palette === 'chatgpt' ? PILL_RADIUS : 8
}

export function getCardRadius(palette: PaletteId): number {
  return palette === 'chatgpt' ? 16 : 12
}

export function getBubbleRadius(palette: PaletteId): number {
  return palette === 'chatgpt' ? 18 : 14
}

export const LAYOUT = {
  sidebarWidth: SIDEBAR_WIDTH,
  inspectorWidth: INSPECTOR_WIDTH,
  paperRadius: PAPER_RADIUS,
  controlRadius: CONTROL_RADIUS,
  cardRadius: CARD_RADIUS,
  composerRadius: COMPOSER_RADIUS,
  popoverRadius: 10,
  dialogRadius: 12,
  pillRadius: PILL_RADIUS,
  toolbarHeight: TOOLBAR_HEIGHT,
  readingMaxWidth: READING_MAX_WIDTH,
  framePadding: 0,
  controlHeight: 28,
  fieldHeight: 32,
} as const

// ── Shadows ──────────────────────────────────────────────────────────────────

export interface ShadowScale {
  /** Subtle control elevation (`--shadow-control`). */
  readonly control: string
  /** 1px palette `line` ring + subtle card/sheet elevation (`--shadow-card`). */
  readonly card: string
  /** 1px palette `line` ring + two-stage popover/dialog/toast elevation (`--shadow-pop`). */
  readonly pop: string
  /** Ambient card elevation without the 1px ring (use when `borderWidth: 1` is already set). */
  readonly cardAmbient: string
  /** Ambient popover elevation without the 1px ring (use when `borderWidth: 1` is already set). */
  readonly popAmbient: string
  /** Soft multi-layered floating lift for the bottom composer card. */
  readonly composer: string
}

export function buildShadows(lineColor: string, appearance: Appearance): ShadowScale {
  if (appearance === 'dark') {
    const cardAmbient = '0 1px 3px rgba(0, 0, 0, 0.24)'
    const popAmbient = '0 4px 12px rgba(0, 0, 0, 0.34), 0 16px 36px rgba(0, 0, 0, 0.44)'
    const composer = '0 4px 18px #00000047, 0 1px 3px #00000033'
    return {
      control: '0 1px 2px rgba(0, 0, 0, 0.22)',
      card: `0 0 0 1px ${lineColor}, ${cardAmbient}`,
      pop: `0 0 0 1px ${lineColor}, ${popAmbient}`,
      cardAmbient,
      popAmbient,
      composer,
    }
  }
  const cardAmbient = '0 1px 3px rgba(0, 0, 0, 0.035)'
  const popAmbient = '0 4px 12px rgba(20, 20, 19, 0.08), 0 16px 36px rgba(20, 20, 19, 0.11)'
  const composer = '0 2px 12px #1414130e, 0 1px 2px #14141308'
  return {
    control: '0 1px 2px rgba(0, 0, 0, 0.045)',
    card: `0 0 0 1px ${lineColor}, ${cardAmbient}`,
    pop: `0 0 0 1px ${lineColor}, ${popAmbient}`,
    cardAmbient,
    popAmbient,
    composer,
  }
}

export const SHADOWS: Record<Appearance, ShadowScale> = {
  light: buildShadows(PALETTE_TOKENS.claude.light.line, 'light'),
  dark: buildShadows(PALETTE_TOKENS.claude.dark.line, 'dark'),
}

export function getShadows(palette: PaletteId, appearance: Appearance): ShadowScale {
  return buildShadows(PALETTE_TOKENS[palette][appearance].line, appearance)
}

// ── NSH `setTheme` Theme Builder ─────────────────────────────────────────────

/** Structurally identical to `Theme` in `"nsh"`, avoiding any NSH runtime import here. */
export interface NshTheme {
  cssVars: {
    theme?: Record<string, string | number>
    light?: Record<string, string | number>
    dark?: Record<string, string | number>
  }
}

function buildNshAppearanceVars(t: PaletteTokens): Record<string, string | number> {
  return {
    background: t.paper,
    foreground: t.ink,
    card: t.raised,
    'card-foreground': t.ink,
    popover: t.raised,
    'popover-foreground': t.ink,
    primary: t.solid,
    'primary-foreground': t.onSolid,
    secondary: t.hoverOnPaper,
    'secondary-foreground': t.title,
    muted: t.hoverOnPaper,
    'muted-foreground': t.muted,
    accent: t.picked,
    'accent-foreground': t.title,
    destructive: t.bad,
    'destructive-foreground': t.paper,
    border: t.line,
    input: t.edge,
    ring: t.accent,

    sidebar: t.frame,
    'sidebar-foreground': t.ink,
    'sidebar-primary': t.solid,
    'sidebar-primary-foreground': t.onSolid,
    'sidebar-accent': t.pressOnFrame,
    'sidebar-accent-foreground': t.title,
    'sidebar-border': t.line,
    'sidebar-ring': t.accent,

    'chart-1': t.accent,
    'chart-2': t.running,
    'chart-3': t.ok,
    'chart-4': t.attn,
    'chart-5': t.syntax.title,

    'syntax-comment': t.syntax.comment,
    'syntax-keyword': t.syntax.keyword,
    'syntax-string': t.syntax.string,
    'syntax-number': t.syntax.number,
    'syntax-title': t.syntax.title,
    'syntax-attribute': t.syntax.attribute,
    'syntax-type': t.syntax.type,
    'syntax-operator': t.syntax.operator,

    'user-bubble': t.userBubble,
    attn: t.attn,
    'attn-bg': t.attnBg,
    'attn-border': t.attnBorder,
    'attn-text': t.attnText,
    'diff-add': t.diffAdd,
    'diff-add-bg': t.diffAddBg,
    'diff-del': t.diffDel,
    'diff-del-bg': t.diffDelBg,
    ok: t.ok,
    'ok-bg': t.okBg,
    running: t.running,
    'running-bg': t.runningBg,
  }
}

/**
 * Builds a complete NSH `Theme` object (`{ cssVars: { theme, light, dark } }`)
 * for `setTheme(...)`, so NSH built-ins (`<TextView>`, `<DiffView>`, menus,
 * popovers, dialogs) automatically follow the active Claude or ChatGPT palette.
 */
export function buildNshTheme(palette: PaletteId): NshTheme {
  const pair = PALETTE_TOKENS[palette]
  return {
    cssVars: {
      theme: {
        radius: `${CARD_RADIUS}px`,
        'radius-sm': `${CONTROL_RADIUS}px`,
        'radius-md': `${CARD_RADIUS}px`,
        'radius-lg': `${PAPER_RADIUS}px`,
        'font-sans': FONT_SANS,
        'font-mono': FONT_MONO,
        'syntax-comment-italic': 1,
      },
      light: buildNshAppearanceVars(pair.light),
      dark: buildNshAppearanceVars(pair.dark),
    },
  }
}
