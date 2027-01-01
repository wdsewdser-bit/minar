import assert from 'node:assert/strict'
import { test } from 'node:test'
import { searchSettings } from '../components/settings/types.ts'
import {
  auditThemeContrast,
  autoFixThemeSlot,
  CUSTOM_CSS_VAR_MAP,
  CUSTOM_THEME_STARTERS,
  compileThemeTokens,
  contrastRatio,
  exportCustomThemeJson,
  normalizeHexColor,
  parseCustomThemeJson,
  sanitizeCustomThemeConfig,
} from './customTheme.ts'
import { PALETTE_TOKENS } from './tokens.ts'
import { DEFAULT_WALLPAPER_SETTINGS, sanitizeWallpaperSettings } from './wallpaperStore.ts'

test('normalizeHexColor handles 3-digit, 6-digit, missing hash, and rejects invalid inputs', () => {
  assert.equal(normalizeHexColor('#ABC'), '#aabbcc')
  assert.equal(normalizeHexColor('2c5d8f'), '#2c5d8f')
  assert.equal(normalizeHexColor('  #F0E3E7 '), '#f0e3e7')
  assert.equal(normalizeHexColor('not-a-color'), null)
  assert.equal(normalizeHexColor('#12345'), null)
  assert.equal(normalizeHexColor(''), null)
})

test('compileThemeTokens derives coherent hover/border/onSolid tokens and guarantees button contrast >= 4.5:1', () => {
  const baseLight = PALETTE_TOKENS.claude.light
  // Test extreme bright yellow accent where white text would fail WCAG AA
  const compiled = compileThemeTokens(baseLight, 'light', {
    paper: '#f2f6fb',
    accent: '#facc15',
  })
  assert.equal(compiled.paper, '#f2f6fb')
  assert.notEqual(compiled.frame, baseLight.frame, 'frame derives harmoniously from custom paper')
  assert.notEqual(compiled.hoverOnPaper, baseLight.hoverOnPaper, 'hover surface recomputes')
  assert.ok(
    contrastRatio(compiled.onSolid, compiled.solid) >= 4.5,
    `onSolid/solid must pass WCAG AA, got ${contrastRatio(compiled.onSolid, compiled.solid).toFixed(2)}`,
  )
  assert.ok(
    contrastRatio(compiled.onSolid, compiled.solidHover) >= 4.5,
    'onSolid/solidHover must pass WCAG AA',
  )
  assert.ok(
    contrastRatio(compiled.muted, compiled.paper) >= 4.5,
    'derived muted ink must remain AA legible on custom paper',
  )
  assert.ok(
    contrastRatio(compiled.hudModel, compiled.paper) >= 4.5,
    'HUD model channel must remain AA legible on custom paper',
  )
})

test('all curated multi-layer starters pass WCAG 2.1 AA in both light and dark appearances', () => {
  for (const starter of CUSTOM_THEME_STARTERS) {
    for (const appearance of ['light', 'dark']) {
      const base = PALETTE_TOKENS.claude[appearance]
      const compiled = compileThemeTokens(base, appearance, starter[appearance])
      const audit = auditThemeContrast(compiled)
      assert.equal(
        audit.overall,
        'pass',
        `Starter ${starter.id} (${appearance}) failed contrast audit: ${audit.issues.join('; ')}`,
      )
    }
  }
})

test('auditThemeContrast detects unreadable combinations and autoFixThemeSlot repairs them', () => {
  const baseDark = PALETTE_TOKENS.claude.dark
  const brokenSlot = {
    paper: '#141820',
    ink: '#222834',
    accent: '#1c222e',
  }
  const brokenCompiled = compileThemeTokens(baseDark, 'dark', brokenSlot)
  const before = auditThemeContrast(brokenCompiled)
  assert.equal(before.overall, 'fail')
  assert.ok(before.issues.length >= 2)

  const fixedSlot = autoFixThemeSlot(baseDark, 'dark', brokenSlot)
  const fixedCompiled = compileThemeTokens(baseDark, 'dark', fixedSlot)
  const after = auditThemeContrast(fixedCompiled)
  assert.equal(
    after.overall,
    'pass',
    `Expected pass after autofix, got: ${after.issues.join('; ')}`,
  )
  assert.equal(fixedCompiled.paper, '#141820', 'autofix preserves chosen paper surface')
})

test('custom theme JSON export/import and sanitization are lossless and defensive', () => {
  const sample = {
    enabled: true,
    light: { paper: '#f6f8fb', accent: '#2c5d8f' },
    dark: { paper: '#171d26', accent: '#7aa9dc' },
  }
  const json = exportCustomThemeJson(sample)
  const parsed = parseCustomThemeJson(json)
  assert.equal(parsed.ok, true)
  if (parsed.ok) {
    assert.deepEqual(parsed.config, sample)
  }

  // Flat JSON shorthand works too
  const flat = parseCustomThemeJson('{"paper":"#ffffff","accent":"#1d4ed8"}')
  assert.equal(flat.ok, true)
  if (flat.ok) {
    assert.equal(flat.config.light.paper, '#ffffff')
    assert.equal(flat.config.dark.accent, '#1d4ed8')
  }

  assert.equal(parseCustomThemeJson('{bad json').ok, false)
  assert.equal(parseCustomThemeJson('{"paper":"red"}').ok, false)
  assert.deepEqual(sanitizeCustomThemeConfig(null), { enabled: false, light: {}, dark: {} })
  assert.ok(CUSTOM_CSS_VAR_MAP.length >= 25)
})

test('sanitizeWallpaperSettings clamps opacity/blur/focal-position safely and rejects malformed values', () => {
  const clamped = sanitizeWallpaperSettings({
    hasImage: true,
    fileName: 'bg.png',
    byteSize: 12345,
    width: 1920,
    height: 1080,
    scrimOpacity: 0.05,
    blurPx: 99,
    fit: 'contain',
    posX: -18,
    posY: 142,
    applyToSidebar: true,
  })
  assert.equal(clamped.scrimOpacity, 0.35)
  assert.equal(clamped.blurPx, 16)
  assert.equal(clamped.fit, 'contain')
  assert.equal(clamped.posX, 0)
  assert.equal(clamped.posY, 100)
  assert.equal(clamped.applyToSidebar, true)

  // Missing posX/posY/applyToSidebar from older localStorage payloads safely default to centered full-window
  const migrated = sanitizeWallpaperSettings({ hasImage: true, fit: 'cover' })
  assert.equal(migrated.posX, 50)
  assert.equal(migrated.posY, 50)
  assert.equal(migrated.applyToSidebar, true)
  assert.equal(
    sanitizeWallpaperSettings({ hasImage: true, applyToSidebar: false }).applyToSidebar,
    false,
  )

  assert.deepEqual(sanitizeWallpaperSettings('corrupted'), DEFAULT_WALLPAPER_SETTINGS)
})

test('settings search indexes custom theme, wallpaper, and statusline controls under appearance', () => {
  for (const query of ['自定义主题', '背景', '状态栏', 'wallpaper', 'statusline']) {
    const hits = searchSettings(query)
    assert.ok(
      hits.some((h) => h.section === 'appearance'),
      `Expected searchSettings("${query}") to match appearance section`,
    )
  }
})
