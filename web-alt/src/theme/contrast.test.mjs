import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import {
  contextSourceLabelZh,
  PERMISSION_POLICY_LABELS,
  PICTURE_STYLE_OPTIONS,
  permissionActionLabelZh,
  TELEMETRY_COPY,
  THINKING_LABELS_FULL,
  THINKING_LABELS_SHORT,
} from './copy.ts'
import {
  buildNshTheme,
  CHATGPT_CHROME_TOKENS,
  CLAUDE_WARM_TOKENS,
  COMPOSER_RADIUS,
  FONT_MONO,
  FONT_SANS,
  FONT_SERIF,
  getCardRadius,
  getComposerRadius,
  getCtaRadius,
  getShadows,
  LAYOUT,
  MODES,
  mixSrgb,
  PALETTE_TOKENS,
  PALETTES,
  PILL_RADIUS,
  PROSE_FONTS,
  SHADOWS,
  SIDEBAR_WIDTH,
  TOOLBAR_HEIGHT,
  WEIGHTS,
} from './tokens.ts'

const HEX6_RE = /^#[0-9a-f]{6}$/i
const HEX8_RE = /^#[0-9a-f]{8}$/i

function hexChannels(hex) {
  assert.ok(
    HEX6_RE.test(hex) || HEX8_RE.test(hex),
    `Expected #rrggbb or #rrggbbaa hex, got "${hex}"`,
  )
  return [1, 3, 5].map((at) => Number.parseInt(hex.slice(at, at + 2), 16) / 255)
}

function hexByteChannels(hex) {
  assert.ok(
    HEX6_RE.test(hex) || HEX8_RE.test(hex),
    `Expected #rrggbb or #rrggbbaa hex, got "${hex}"`,
  )
  return [1, 3, 5].map((at) => Number.parseInt(hex.slice(at, at + 2), 16))
}

function relativeLuminance(hex) {
  assert.ok(HEX6_RE.test(hex), `WCAG luminance requires opaque #rrggbb color, got "${hex}"`)
  const [r, g, b] = hexChannels(hex).map((c) =>
    c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4,
  )
  return 0.2126 * r + 0.7152 * g + 0.0722 * b
}

function contrastRatio(a, b) {
  const [low, high] = [relativeLuminance(a), relativeLuminance(b)].sort((x, y) => x - y)
  return (high + 0.05) / (low + 0.05)
}

/** Converts an sRGB #rrggbb hex string to OKLCH { L, C, H } for chroma discipline audits. */
function hexToOklch(hex) {
  const [r, g, b] = hexChannels(hex).map((c) =>
    c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4,
  )
  const l = 0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b
  const m = 0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b
  const s = 0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b
  const l3 = Math.cbrt(l)
  const m3 = Math.cbrt(m)
  const s3 = Math.cbrt(s)
  const L = 0.2104542553 * l3 + 0.793617785 * m3 - 0.0040720468 * s3
  const a = 1.9779984951 * l3 - 2.428592205 * m3 + 0.4505937099 * s3
  const bCh = 0.0259040371 * l3 + 0.7827717662 * m3 - 0.808675766 * s3
  const C = Math.hypot(a, bCh)
  const H = ((Math.atan2(bCh, a) * 180) / Math.PI + 360) % 360
  return { L, C, H }
}

const CLAUDE_NEUTRAL_SURFACE_KEYS = [
  'frame',
  'paper',
  'raised',
  'userBubble',
  'picked',
  'line',
  'edge',
  'tint',
  'hoverOnFrame',
  'pressOnFrame',
  'hoverOnPaper',
  'pressOnPaper',
  'hoverOnRaised',
  'pressOnRaised',
  'activeRow',
  'selectedActiveRow',
]

/**
 * WCAG 2.1 AA contrast matrix:
 * - Normal text: >= 4.5:1
 * - Non-text UI controls / icons / active borders: >= 3.0:1
 */
const CONTRAST_PAIRS = [
  [
    'title',
    [
      'frame',
      'paper',
      'raised',
      'userBubble',
      'picked',
      'hit',
      'hoverOnFrame',
      'pressOnFrame',
      'hoverOnPaper',
      'pressOnPaper',
      'hoverOnRaised',
      'pressOnRaised',
      'activeRow',
      'selectedActiveRow',
      'attnBg',
      'diffAddBg',
      'diffAddWordBg',
      'diffDelBg',
      'diffDelWordBg',
      'okBg',
      'runningBg',
      'badBg',
    ],
    4.5,
  ],
  [
    'ink',
    [
      'frame',
      'paper',
      'raised',
      'userBubble',
      'picked',
      'hoverOnFrame',
      'pressOnFrame',
      'hoverOnPaper',
      'pressOnPaper',
      'hoverOnRaised',
      'pressOnRaised',
      'activeRow',
      'selectedActiveRow',
      'attnBg',
      'diffAddBg',
      'diffAddWordBg',
      'diffDelBg',
      'diffDelWordBg',
      'okBg',
      'runningBg',
      'badBg',
    ],
    4.5,
  ],
  [
    'muted',
    [
      'frame',
      'paper',
      'raised',
      'userBubble',
      'picked',
      'hoverOnFrame',
      'pressOnFrame',
      'hoverOnPaper',
      'pressOnPaper',
      'hoverOnRaised',
      'pressOnRaised',
      'activeRow',
      'selectedActiveRow',
      'attnBg',
      'diffAddBg',
      'diffDelBg',
      'okBg',
      'runningBg',
      'badBg',
    ],
    4.5,
  ],

  ['onSolid', ['solid', 'solidHover', 'solidPress'], 4.5],
  ['paper', ['bad', 'badHover'], 4.5],
  ['bad', ['paper', 'raised', 'badBg'], 4.5],

  ['attnText', ['paper', 'raised', 'attnBg'], 4.5],
  ['diffAdd', ['paper', 'raised', 'diffAddBg', 'diffAddWordBg'], 4.5],
  ['diffDel', ['paper', 'raised', 'diffDelBg', 'diffDelWordBg'], 4.5],
  ['ok', ['paper', 'raised', 'okBg'], 4.5],
  ['running', ['paper', 'raised', 'runningBg'], 4.5],

  ['hudModel', ['paper', 'hoverOnPaper'], 4.5],
  ['hudContext', ['paper', 'hoverOnPaper'], 4.5],
  ['hudCache', ['paper', 'hoverOnPaper', 'hudCacheBg'], 4.5],
  ['hudQuota', ['paper', 'hoverOnPaper'], 4.5],

  ['accent', ['frame', 'paper', 'raised'], 3.0],
  ['box', ['paper', 'raised', 'picked'], 3.0],
  ['attn', ['paper', 'raised', 'attnBg'], 3.0],
  ['attnBorder', ['paper', 'raised', 'attnBg'], 3.0],
]

for (const { id: paletteId } of PALETTES) {
  for (const appearance of ['light', 'dark']) {
    const tokens = PALETTE_TOKENS[paletteId][appearance]

    test(`${paletteId} (${appearance}) meets WCAG 2.1 AA contrast across all text & control pairs`, () => {
      const failures = []
      for (const [front, backs, minimum] of CONTRAST_PAIRS) {
        const fg = tokens[front]
        assert.equal(typeof fg, 'string', `Missing token "${front}"`)
        for (const back of backs) {
          const bg = tokens[back]
          assert.equal(typeof bg, 'string', `Missing token "${back}"`)
          const ratio = contrastRatio(fg, bg)
          if (ratio < minimum) {
            failures.push(`${front}(${fg}) / ${back}(${bg}) = ${ratio.toFixed(2)} < ${minimum}`)
          }
        }
      }
      assert.deepEqual(failures, [])
    })

    test(`${paletteId} (${appearance}) obeys recessed sidebar (ΔL > 0) and clear ink/muted hierarchy`, () => {
      const lumPaper = relativeLuminance(tokens.paper)
      const lumFrame = relativeLuminance(tokens.frame)
      assert.ok(
        lumPaper > lumFrame,
        `${paletteId}.${appearance}: sidebar frame (${tokens.frame}, L=${lumFrame.toFixed(4)}) must be darker than paper (${tokens.paper}, L=${lumPaper.toFixed(4)})`,
      )

      const inkRatio = contrastRatio(tokens.ink, tokens.paper)
      const mutedRatio = contrastRatio(tokens.muted, tokens.paper)
      assert.ok(
        inkRatio - mutedRatio >= 2.0,
        `${paletteId}.${appearance}: ink (${inkRatio.toFixed(2)}) and muted (${mutedRatio.toFixed(2)}) must maintain >= 2.0 contrast hierarchy separation`,
      )

      if (appearance === 'dark') {
        // Anti-halation glare guard (prevents fizzy_lake >14:1 cold white glare)
        assert.ok(
          inkRatio <= 13.5,
          `${paletteId}.dark: primary body ink contrast ${inkRatio.toFixed(2)} exceeds 13.5:1 anti-halation ceiling`,
        )
      }
    })

    test(`${paletteId} (${appearance}) syntax tokens meet WCAG 2.1 AA (>= 4.5) on paper & raised`, () => {
      const syntaxKeys = [
        'comment',
        'keyword',
        'string',
        'number',
        'title',
        'attribute',
        'type',
        'operator',
      ]
      const failures = []
      for (const key of syntaxKeys) {
        const fg = tokens.syntax[key]
        assert.ok(HEX6_RE.test(fg), `syntax.${key} must be #rrggbb, got "${fg}"`)
        for (const surface of ['paper', 'raised']) {
          const ratio = contrastRatio(fg, tokens[surface])
          if (ratio < 4.5) {
            failures.push(
              `syntax.${key}(${fg}) / ${surface}(${tokens[surface]}) = ${ratio.toFixed(2)} < 4.5`,
            )
          }
        }
      }
      assert.deepEqual(failures, [])
    })

    test(`${paletteId} (${appearance}) solid surface mixes match exact sRGB color-mix formulas`, () => {
      assert.equal(tokens.hoverOnFrame, mixSrgb(tokens.tint, tokens.frame, 0.05))
      assert.equal(tokens.pressOnFrame, mixSrgb(tokens.tint, tokens.frame, 0.1))
      assert.equal(tokens.hoverOnPaper, mixSrgb(tokens.tint, tokens.paper, 0.05))
      assert.equal(tokens.pressOnPaper, mixSrgb(tokens.tint, tokens.paper, 0.1))
      assert.equal(tokens.hoverOnRaised, mixSrgb(tokens.tint, tokens.raised, 0.05))
      assert.equal(tokens.pressOnRaised, mixSrgb(tokens.tint, tokens.raised, 0.1))
      assert.equal(tokens.activeRow, mixSrgb(tokens.tint, tokens.paper, 0.05))
      assert.equal(tokens.selectedActiveRow, mixSrgb(tokens.tint, tokens.picked, 0.04))
    })
  }
}

test('Claude palette neutral surfaces preserve warm bias (R >= G >= B) and stay anti-yellow (OKLCH C <= 0.010)', () => {
  for (const appearance of ['light', 'dark']) {
    const tokens = PALETTE_TOKENS.claude[appearance]
    for (const key of CLAUDE_WARM_TOKENS) {
      const hex = tokens[key]
      const [r, g, b] = hexByteChannels(hex)
      assert.ok(
        r >= g && g >= b,
        `claude.${appearance}.${key} (${hex}) broke warm bias R(${r}) >= G(${g}) >= B(${b})`,
      )
    }
    for (const key of CLAUDE_NEUTRAL_SURFACE_KEYS) {
      const hex = tokens[key]
      const { C } = hexToOklch(hex)
      assert.ok(
        C <= 0.01,
        `claude.${appearance}.${key} (${hex}) OKLCH chroma C=${C.toFixed(4)} exceeds 0.010 anti-yellow ceiling`,
      )
    }
  }
})

test('ChatGPT palette structural/chrome tokens are strictly zero-chroma (R === G === B)', () => {
  assert.ok(
    CHATGPT_CHROME_TOKENS.includes('userBubble'),
    'CHATGPT_CHROME_TOKENS must include userBubble',
  )
  for (const appearance of ['light', 'dark']) {
    const tokens = PALETTE_TOKENS.chatgpt[appearance]
    for (const key of CHATGPT_CHROME_TOKENS) {
      const hex = tokens[key]
      const [r, g, b] = hexChannels(hex)
      assert.equal(r, g, `chatgpt.${appearance}.${key} (${hex}) has R !== G`)
      assert.equal(g, b, `chatgpt.${appearance}.${key} (${hex}) has G !== B`)
    }
  }
})

test('buildNshTheme emits valid NSH Theme cssVars accepted by setTheme', () => {
  const requiredAppearanceKeys = [
    'background',
    'foreground',
    'card',
    'card-foreground',
    'popover',
    'popover-foreground',
    'primary',
    'primary-foreground',
    'secondary',
    'secondary-foreground',
    'muted',
    'muted-foreground',
    'accent',
    'accent-foreground',
    'destructive',
    'border',
    'input',
    'ring',
    'sidebar',
    'sidebar-foreground',
    'syntax-comment',
    'syntax-keyword',
    'syntax-string',
    'syntax-number',
    'syntax-title',
    'syntax-attribute',
    'syntax-type',
    'syntax-operator',
  ]

  for (const { id: paletteId } of PALETTES) {
    const theme = buildNshTheme(paletteId)
    assert.ok(theme.cssVars.theme, 'cssVars.theme must be present')
    assert.ok(theme.cssVars.light, 'cssVars.light must be present')
    assert.ok(theme.cssVars.dark, 'cssVars.dark must be present')

    assert.match(String(theme.cssVars.theme.radius), /^\d+(\.\d+)?(px|rem)$/)
    assert.equal(theme.cssVars.theme['font-sans'], FONT_SANS)
    assert.equal(theme.cssVars.theme['font-mono'], FONT_MONO)
    assert.equal(theme.cssVars.theme['syntax-comment-italic'], 1)

    for (const mode of ['light', 'dark']) {
      const vars = theme.cssVars[mode]
      for (const key of requiredAppearanceKeys) {
        const value = vars[key]
        assert.equal(typeof value, 'string', `${paletteId}.${mode}.${key} must be a color string`)
        assert.ok(
          HEX6_RE.test(value) || HEX8_RE.test(value),
          `${paletteId}.${mode}.${key} invalid color "${value}"`,
        )
      }
      for (const [k, v] of Object.entries(vars)) {
        assert.ok(
          typeof v === 'string' || typeof v === 'number',
          `${paletteId}.${mode}.${k} must be string | number`,
        )
      }
    }

    assert.deepEqual(
      Object.keys(theme.cssVars.light).sort(),
      Object.keys(theme.cssVars.dark).sort(),
    )
  }
})

test('typography, morphology, layout, shadow, and mature terminology invariants hold', () => {
  assert.deepEqual(
    PALETTES.map((p) => p.name),
    ['Claude', 'ChatGPT'],
  )
  assert.deepEqual(
    MODES.map((m) => m.name),
    ['跟随系统', '浅色', '深色'],
  )
  assert.deepEqual(
    PROSE_FONTS.map((f) => f.id),
    ['serif', 'sans'],
  )
  assert.ok(FONT_SERIF.includes('Georgia'))

  // Unified integer weight scale (matches static Inter + Noto Sans SC + Noto Serif SC)
  assert.ok(FONT_SANS.includes('Inter') && FONT_SANS.includes('Noto Sans SC'))
  assert.ok(FONT_SERIF.includes('Noto Serif') && FONT_SERIF.includes('Noto Serif SC'))
  assert.ok(WEIGHTS.light.variable.strong >= 600)
  assert.ok(WEIGHTS.dark.variable.strong >= 600)
  assert.equal(WEIGHTS.dark.strong, '600')

  // Palette structural morphology differentiation
  assert.equal(SIDEBAR_WIDTH, 244)
  assert.equal(TOOLBAR_HEIGHT, 44)
  assert.equal(LAYOUT.framePadding, 0)
  assert.equal(COMPOSER_RADIUS, 16)
  assert.equal(getComposerRadius('claude'), 16)
  assert.equal(getComposerRadius('chatgpt'), 24)
  assert.equal(getCtaRadius('claude'), 8)
  assert.equal(getCtaRadius('chatgpt'), PILL_RADIUS)
  assert.equal(getCardRadius('claude'), 12)
  assert.equal(getCardRadius('chatgpt'), 16)

  // Mature terminology sanity (accurate Harness permission copy; English effort scale; PR #252 condensed)
  assert.equal(permissionActionLabelZh('bash'), '执行命令')
  assert.equal(permissionActionLabelZh('edit'), '修改文件')
  assert.equal(PERMISSION_POLICY_LABELS.default, '每次询问')
  assert.equal(PERMISSION_POLICY_LABELS.auto_edits, '允许编辑')
  assert.equal(PERMISSION_POLICY_LABELS.auto_approve, '全部允许')
  assert.equal(THINKING_LABELS_SHORT.off, 'Off')
  assert.equal(THINKING_LABELS_SHORT.low, 'Low')
  assert.equal(THINKING_LABELS_SHORT.medium, 'Medium')
  assert.equal(THINKING_LABELS_SHORT.high, 'High')
  assert.equal(THINKING_LABELS_SHORT.xhigh, 'Xhigh')
  assert.equal(THINKING_LABELS_SHORT.max, 'Max')
  assert.equal(THINKING_LABELS_FULL.xhigh, 'Xhigh')
  assert.equal(THINKING_LABELS_FULL.max, 'Max')
  assert.equal(contextSourceLabelZh('reported_canonical'), '接口实测')
  assert.equal(contextSourceLabelZh('local_estimated'), '本地估算')
  assert.equal(TELEMETRY_COPY.handoffSoftRemind, '换窗提醒')
  assert.equal(TELEMETRY_COPY.handoffAutoRollover, '自动换窗')
  assert.ok(
    !Object.values(TELEMETRY_COPY).some(
      (v) => v.includes('模型实报') || v.includes('交接') || v.includes('·'),
    ),
    'TELEMETRY_COPY must avoid raw backend jargon and middle-dot concatenation',
  )
  assert.ok(
    PICTURE_STYLE_OPTIONS.some((opt) => opt.value === 'condensed'),
    'PICTURE_STYLE_OPTIONS must expose upstream PR #252 condensed style',
  )

  for (const appearance of ['light', 'dark']) {
    assert.ok(SHADOWS[appearance].control.length > 0)
    assert.ok(SHADOWS[appearance].card.includes('0 0 0 1px'))
    assert.ok(SHADOWS[appearance].pop.includes('0 0 0 1px'))
    assert.ok(SHADOWS[appearance].composer.length > 0)
    for (const { id: paletteId } of PALETTES) {
      const s = getShadows(paletteId, appearance)
      assert.ok(s.card.includes(PALETTE_TOKENS[paletteId][appearance].line))
      assert.ok(s.pop.includes(PALETTE_TOKENS[paletteId][appearance].line))
      assert.equal(s.composer, SHADOWS[appearance].composer)
    }
  }
})

test('all UI components, MinarApp, and copy.ts contain zero middle-dot (·) separators', () => {
  const srcRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
  const targets = [path.join(srcRoot, 'MinarApp.tsx'), path.join(srcRoot, 'theme', 'copy.ts')]
  const walk = (dir) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name)
      if (entry.isDirectory()) walk(full)
      else if (entry.name.endsWith('.ts') || entry.name.endsWith('.tsx')) targets.push(full)
    }
  }
  walk(path.join(srcRoot, 'components'))

  const offenders = []
  for (const file of targets) {
    const text = fs.readFileSync(file, 'utf8')
    const lines = text.split(/\r?\n/)
    lines.forEach((line, idx) => {
      if (line.includes('·')) {
        offenders.push(`${path.relative(srcRoot, file)}:${idx + 1}: ${line.trim()}`)
      }
    })
  }
  assert.deepEqual(
    offenders,
    [],
    `Found forbidden middle-dot (·) in UI source:\n${offenders.join('\n')}`,
  )
})
